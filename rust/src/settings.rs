//! Editing the config from the browser.
//!
//! The GUI is a config editor, nothing more: the runtime already watches the file's mtime and
//! rebuilds itself, so writing a file here is the whole feature. No new machinery, no restart.
//!
//! **Byte-preserving by design.** The operator wrote comments in this file. A round-trip through
//! `toml::Table` would silently delete every one of them, so edits are line surgery on the section
//! that changes and the rest of the file is left exactly as it was.
//!
//! Every writer is called from an authenticated route, and none of them trusts its input: a value
//! that would not parse is refused rather than written, because a config the loader cannot read
//! leaves the node with no settings at all.

use std::path::{Path, PathBuf};

/// Replace the value of `key` inside `[section]`, creating the section if absent.
///
/// Returns whether the file changed, so a no-op write does not touch the mtime and make the
/// runtime reload for nothing.
fn set_in_section(text: &str, section: &str, key: &str, value: &str) -> (String, bool) {
    let header = format!("[{section}]");
    let mut out: Vec<String> = Vec::new();
    let mut in_section = false;
    let mut replaced = false;
    let mut section_seen = false;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            // Leaving the section without having found the key: insert it there, before the next
            // header swallows the position.
            if in_section && !replaced {
                out.push(format!("{key} = {value}"));
                replaced = true;
            }
            in_section = trimmed == header;
            if in_section {
                section_seen = true;
            }
            out.push(line.to_string());
            continue;
        }
        if in_section {
            let matches_key = trimmed
                .split_once('=')
                .map(|(k, _)| k.trim() == key)
                .unwrap_or(false);
            if matches_key {
                out.push(format!("{key} = {value}"));
                replaced = true;
                continue;
            }
        }
        out.push(line.to_string());
    }
    if in_section && !replaced {
        out.push(format!("{key} = {value}"));
        replaced = true;
    }
    if !section_seen {
        if !out.is_empty() && !out.last().map(|l| l.trim().is_empty()).unwrap_or(true) {
            out.push(String::new());
        }
        out.push(header);
        out.push(format!("{key} = {value}"));
        replaced = true;
    }
    let mut joined = out.join("\n");
    if !joined.ends_with('\n') {
        joined.push('\n');
    }
    (joined, replaced)
}

/// Set a top-level key (not inside any table).
/// Drop a top-level key entirely, so "unset" round-trips as absent rather than as a wrong value.
fn remove_key(text: &str, key: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for line in text.lines() {
        let t = line.trim_start();
        // Only before the first table, which is where top-level keys live.
        if t.starts_with('[') && out.iter().any(|l| l.trim_start().starts_with('[')) {
            out.push(line);
            continue;
        }
        let is_key = t.split('=').next().map(str::trim) == Some(key) && t.contains('=');
        // A key inside a table belongs to that table and is not ours to touch.
        let in_table = out.iter().any(|l| l.trim_start().starts_with('['));
        if is_key && !in_table {
            continue;
        }
        out.push(line);
    }
    let mut s = out.join("\n");
    if text.ends_with('\n') {
        s.push('\n');
    }
    s
}

/// Day names in the order `Quiet::days` indexes them: 0 is Sunday.
const DAY_KEYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

/// Set one key inside `[backup.drive]`, creating the table if it is absent.
///
/// Same surgical approach as `set_drive_enabled`: the operator's comments and unrelated keys survive,
/// which a TOML round-trip would not preserve.
fn set_drive_key(text: &str, key: &str, value: &str) -> String {
    let mut lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();
    let header = lines.iter().position(|l| l.trim() == "[backup.drive]");

    match header {
        Some(i) => {
            let mut end = lines.len();
            for j in i + 1..lines.len() {
                if lines[j].trim_start().starts_with('[') {
                    end = j;
                    break;
                }
            }
            let existing = (i + 1..end).find(|&j| {
                lines[j].split('=').next().map(str::trim) == Some(key)
            });
            let rendered = if value.is_empty() {
                None
            } else {
                Some(format!("{key} = \"{value}\""))
            };
            match (existing, rendered) {
                (Some(j), Some(line)) => lines[j] = line,
                (Some(j), None) => {
                    lines.remove(j);
                }
                (None, Some(line)) => lines.insert(i + 1, line),
                (None, None) => {}
            }
        }
        None => {
            if value.is_empty() {
                return text.to_string();
            }
            lines.push(String::new());
            lines.push("[backup.drive]".to_string());
            lines.push(format!("{key} = \"{value}\""));
        }
    }

    let mut s = lines.join("\n");
    if text.ends_with('\n') {
        s.push('\n');
    }
    s
}

/// Replace every `[[quiet]]` block with the given ones, leaving the rest of the file untouched.
///
/// A block runs from its `[[quiet]]` header to the next header of any kind. Removing all of them first
/// and appending the new set is what makes "delete a window" work; editing them in place would leave
/// orphans when the operator goes from three windows to one.
fn replace_quiet_blocks(text: &str, blocks: &[String]) -> String {
    let mut kept: Vec<String> = Vec::new();
    let mut skipping = false;
    for line in text.lines() {
        let t = line.trim_start();
        let is_header = t.starts_with('[');
        if is_header {
            skipping = t == "[[quiet]]";
        }
        if skipping {
            continue;
        }
        kept.push(line.to_string());
    }

    // Drop trailing blank lines left behind, so repeated saves do not accumulate them.
    while kept.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        kept.pop();
    }

    let mut out = kept.join("\n");
    if !blocks.is_empty() {
        out.push_str("\n\n");
        out.push_str(&blocks.join("\n"));
    }
    out.push('\n');
    out
}

/// Set `[backup.drive] enabled`, creating the tables if they are absent.
///
/// Nested, so `set_top_level` cannot help. Written as its own small editor rather than a TOML
/// rewrite, because a full serialise would reformat every comment the operator wrote.
/// Whether `[backup.drive]` holds both halves of an OAuth client.
fn drive_client_is_set(text: &str) -> bool {
    let mut inside = false;
    let (mut id, mut secret) = (false, false);
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            inside = l == "[backup.drive]";
            continue;
        }
        if !inside || l.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = l.split_once('=') {
            let v = v.trim().trim_matches('"');
            match k.trim() {
                "client_id" => id = !v.is_empty(),
                "client_secret" => secret = !v.is_empty(),
                _ => {}
            }
        }
    }
    id && secret
}

/// `[portainer] url` and `token_file`. The key itself never goes in this file — it gets its own
/// 0600 file, and this table only says where that file is.
fn set_portainer(text: &str, url: &str, token_file: &str) -> String {
    let mut lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();
    let start = lines.iter().position(|l| l.trim() == "[portainer]");
    match start {
        Some(i) => {
            // The table's own keys end at the next header or the end of the file.
            let end = lines
                .iter()
                .enumerate()
                .skip(i + 1)
                .find(|(_, l)| l.trim_start().starts_with('['))
                .map(|(j, _)| j)
                .unwrap_or(lines.len());
            let mut seen_url = false;
            let mut seen_token = false;
            for line in lines.iter_mut().take(end).skip(i + 1) {
                let trimmed = line.trim_start().to_string();
                if trimmed.starts_with("url") && trimmed.contains('=') {
                    *line = format!("url = \"{url}\"");
                    seen_url = true;
                } else if trimmed.starts_with("token_file") && trimmed.contains('=') {
                    *line = format!("token_file = \"{token_file}\"");
                    seen_token = true;
                }
            }
            let mut insert_at = end;
            if !seen_token {
                lines.insert(insert_at, format!("token_file = \"{token_file}\""));
                insert_at += 1;
            }
            if !seen_url {
                lines.insert(insert_at, format!("url = \"{url}\""));
            }
            let mut out = lines.join("\n");
            out.push('\n');
            out
        }
        None => {
            let mut out = text.to_string();
            if !out.ends_with('\n') && !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!(
                "\n[portainer]\nurl = \"{url}\"\ntoken_file = \"{token_file}\"\n"
            ));
            out
        }
    }
}

fn set_drive_enabled(text: &str, on: bool) -> String {
    let want = if on { "true" } else { "false" };
    let mut lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();

    // Where `[backup.drive]` starts, and where its keys end.
    let mut start = None;
    for (i, l) in lines.iter().enumerate() {
        if l.trim() == "[backup.drive]" {
            start = Some(i);
            break;
        }
    }

    match start {
        Some(i) => {
            // Replace an existing `enabled` inside the table, else insert one under the header.
            let mut end = lines.len();
            for j in i + 1..lines.len() {
                if lines[j].trim_start().starts_with('[') {
                    end = j;
                    break;
                }
            }
            if let Some(k) = (i + 1..end).find(|&j| lines[j].trim_start().starts_with("enabled")) {
                lines[k] = format!("enabled = {want}");
            } else {
                lines.insert(i + 1, format!("enabled = {want}"));
            }
        }
        None => {
            if !on {
                // Absent and off are the same thing; do not add a table just to say "off".
                return text.to_string();
            }
            lines.push(String::new());
            lines.push("[backup.drive]".to_string());
            lines.push(format!("enabled = {want}"));
        }
    }

    let mut s = lines.join("\n");
    if text.ends_with('\n') {
        s.push('\n');
    }
    s
}

fn set_top_level(text: &str, key: &str, value: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut replaced = false;
    let mut seen_first_header = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            if !seen_first_header && !replaced {
                out.push(format!("{key} = {value}"));
                replaced = true;
            }
            seen_first_header = true;
            out.push(line.to_string());
            continue;
        }
        if !seen_first_header
            && trimmed
                .split_once('=')
                .map(|(k, _)| k.trim() == key)
                .unwrap_or(false)
        {
            out.push(format!("{key} = {value}"));
            replaced = true;
            continue;
        }
        out.push(line.to_string());
    }
    if !replaced {
        out.insert(0, format!("{key} = {value}"));
    }
    let mut joined = out.join("\n");
    if !joined.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

/// Replace the `[[sink]]` block of one kind, leaving every other block untouched.
///
/// `sink` is an array of tables, which `set_top_level` and `set_in_section` cannot express: a block
/// spans several lines and reappears further down the file. The whole file is walked once, blocks of
/// other kinds are copied verbatim, and the target block is rebuilt from scratch.
///
/// Two rules that exist because getting them wrong is silent:
///   `enabled` is always written explicitly, so a switched-off route can never be mistaken for a
///   config written before the field existed, which the reader defaults to true.
///   A block belonging to another kind is never rewritten, not even to reformat it, because that is
///   how an operator's disabled route comes back to life.
pub fn write_sink(text: &str, kind: &str, fields: &serde_json::Value) -> String {
    // The kind lives inside the block, so a block cannot be identified until it has been collected.
    // One walk: gather blocks, then decide.
    let mut blocks: Vec<Vec<String>> = Vec::new();
    let mut preamble: Vec<String> = Vec::new();
    let mut current: Option<Vec<String>> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == "[[sink]]" {
            if let Some(b) = current.take() {
                blocks.push(b);
            }
            current = Some(vec![line.to_string()]);
            continue;
        }
        if trimmed.starts_with('[') {
            if let Some(b) = current.take() {
                blocks.push(b);
            }
            preamble.push(line.to_string());
            continue;
        }
        match current.as_mut() {
            Some(b) => b.push(line.to_string()),
            None => preamble.push(line.to_string()),
        }
    }
    if let Some(b) = current.take() {
        blocks.push(b);
    }

    let kind_of = |block: &[String]| -> String {
        for l in block {
            if let Some((k, v)) = l.trim().split_once('=') {
                if k.trim() == "type" {
                    return v.trim().trim_matches('"').to_string();
                }
            }
        }
        String::new()
    };

    let mut kept: Vec<Vec<String>> = Vec::new();
    let mut replaced = false;
    for b in blocks {
        if kind_of(&b) == kind {
            if fields.is_null() {
                replaced = true;
                continue; // cleared: drop the block entirely
            }
            kept.push(rebuild_sink(&b, kind, fields));
            replaced = true;
        } else {
            kept.push(b);
        }
    }
    if !replaced && !fields.is_null() {
        kept.push(rebuild_sink(&[], kind, fields));
    }

    let mut out: Vec<String> = preamble;
    while out.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        out.pop();
    }
    if !out.is_empty() && !kept.is_empty() {
        out.push(String::new());
    }
    for (i, b) in kept.iter().enumerate() {
        if i > 0 {
            out.push(String::new());
        }
        out.extend(b.iter().cloned());
    }
    let mut joined = out.join("\n");
    if !joined.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

/// One `[[sink]]` block. Values present in `fields` are set, values absent keep what the block had,
/// except `enabled`, which is always written.
fn rebuild_sink(old: &[String], kind: &str, fields: &serde_json::Value) -> Vec<String> {
    let get = |k: &str| old.iter().find_map(|l| {
        let (a, b) = l.trim().split_once('=')?;
        (a.trim() == k).then(|| b.trim().to_string())
    });
    let str_of = |k: &str| fields.get(k).and_then(|v| v.as_str()).map(|s| format!("{s:?}"));
    let bool_of = |k: &str| fields.get(k).and_then(|v| v.as_bool()).map(|b| b.to_string());

    let mut out = vec!["[[sink]]".to_string()];
    out.push(format!("type = {kind:?}"));
    // Explicit always: a missing key would read back as enabled and silently resurrect a route the
    // operator switched off.
    let enabled = bool_of("enabled")
        .or_else(|| get("enabled"))
        .unwrap_or_else(|| "true".to_string());
    out.push(format!("enabled = {enabled}"));
    out.push(format!("url = {}", str_of("url").or_else(|| get("url")).unwrap_or_else(|| "\"\"".into())));
    // Only ntfy has a topic; writing an empty one to a webhook would be noise in the file.
    if kind == "ntfy" {
        out.push(format!("topic = {}", str_of("topic").or_else(|| get("topic")).unwrap_or_else(|| "\"\"".into())));
    }
    // Only telegram addresses a chat. Same rule: no empty keys in a block that cannot use them.
    if kind == "telegram" {
        out.push(format!("chat_id = {}", str_of("chat_id").or_else(|| get("chat_id")).unwrap_or_else(|| "\"\"".into())));
    }
    let token = str_of("token_env").or_else(|| get("token_env")).unwrap_or_else(|| "\"\"".into());
    out.push(format!("token_env = {token}"));
    let proxy = bool_of("use_proxy")
        .or_else(|| get("use_proxy"))
        .unwrap_or_else(|| "false".to_string());
    out.push(format!("use_proxy = {proxy}"));
    // Written only when set, so a node that never uses a proxy keeps a clean config file.
    for key in ["http_proxy", "socks_proxy"] {
        let v = str_of(key).or_else(|| get(key)).unwrap_or_else(|| "\"\"".into());
        if v != "\"\"" {
            out.push(format!("{key} = {v}"));
        }
    }
    out
}

/// One proxy for the whole node, written into every `[[sink]]` block.
///
/// The config format keeps proxy state per route, so a single operator-facing setting has to fan out.
/// Doing it here rather than in the sinks means each sink still decides which endpoint it needs
/// (`proxy_endpoint()`), and a new sink inherits the proxy without extra plumbing.
fn write_proxy(text: &str, on: bool, http: &str, socks: &str) -> String {
    // Split into blocks, rewrite the proxy keys inside each [[sink]], leave everything else alone.
    let mut out: Vec<String> = Vec::new();
    let mut block: Vec<String> = Vec::new();
    let mut in_sink = false;

    let flush = |block: &mut Vec<String>, out: &mut Vec<String>, in_sink: bool| {
        if !in_sink {
            out.append(block);
            return;
        }
        // Drop the three keys we own, wherever they sit in the block.
        block.retain(|l| {
            let k = l.trim().split_once('=').map(|(a, _)| a.trim()).unwrap_or("");
            !matches!(k, "use_proxy" | "http_proxy" | "socks_proxy")
        });
        let mut lines = std::mem::take(block);
        lines.push(format!("use_proxy = {on}"));
        if !http.trim().is_empty() {
            lines.push(format!("http_proxy = {:?}", http.trim()));
        }
        if !socks.trim().is_empty() {
            lines.push(format!("socks_proxy = {:?}", socks.trim()));
        }
        out.append(&mut lines);
    };

    for line in text.lines() {
        let t = line.trim();
        if t == "[[sink]]" {
            flush(&mut block, &mut out, in_sink);
            block.clear();
            in_sink = true;
            block.push("[[sink]]".to_string());
            continue;
        }
        // A new table of any other kind ends the sink we were in.
        if t.starts_with('[') && in_sink {
            flush(&mut block, &mut out, in_sink);
            block.clear();
            in_sink = false;
        }
        block.push(line.to_string());
    }
    flush(&mut block, &mut out, in_sink);

    let mut s = out.join("\n");
    if !s.ends_with('\n') {
        s.push('\n');
    }
    s
}

/// Quote a value for a TOML basic string.
///
/// A bare backslash inside a basic string is an invalid escape sequence, and TOML refuses the whole
/// file rather than that one value. A service named `Back\up` would take the config down and leave
/// the node running on defaults, which is the failure this code exists to prevent.
fn toml_string(v: &str) -> String {
    let mut out = String::with_capacity(v.len() + 2);
    out.push('"');
    for c in v.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            // TOML forbids the remaining control characters raw, and a JSON body can carry them:
            // one \u0000 in a name was enough to write a config the loader then refused.
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\u{:04X}", c as u32))
            }
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Write a config only if the result parses.
///
/// Every writer goes through here. A route that appends text it was handed has no other way to
/// know it did not just break the file, and a config the loader cannot read leaves the node with no
/// settings at all.
fn write_checked(path: &Path, text: &str) -> Result<(), String> {
    let probe = path.with_extension("probe.toml");
    std::fs::write(&probe, text).map_err(|e| format!("cannot check the new config: {e}"))?;
    let parsed = crate::config::load(Some(&probe));
    let _ = std::fs::remove_file(&probe);
    parsed.map_err(|e| format!("that change would write a config that does not parse: {e}"))?;
    write(path, text)
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    // Write beside the target and rename, so a crash mid-write cannot leave a truncated config
    // that the runtime would then load as broken.
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("cannot replace {}: {e}", path.display()))?;
    Ok(())
}

/// Apply the fields the settings page can change. Only the keys present in `changes` move.
pub fn apply(path: &Path, changes: &serde_json::Value) -> Result<Vec<String>, String> {
    let mut text = std::fs::read_to_string(path).unwrap_or_default();
    let mut changed: Vec<String> = Vec::new();

    fn note(changed: &mut Vec<String>, name: &str) {
        changed.push(name.to_string());
    }

    // TLS paths live at the top level, beside report_to. Written with the same quoting rule as
    // every other string, because a bare empty value is invalid TOML and takes the node down.
    for key in ["tls_cert", "tls_key"] {
        if let Some(v) = changes.get(key).and_then(|x| x.as_str()) {
            let before = text.clone();
            text = set_top_level(&text, key, &format!("{v:?}"));
            if before != text {
                note(&mut changed, key);
            }
        }
    }

    // A route's settings arrive as `{"sink": {"kind": "ntfy", "enabled": true, ...}}`. A null sink
    // means the operator cleared that route, which is the only case that deletes the block.
    // The Proxy tab sets one proxy for the whole node, so it is one setting rather than a field on
    // every route: `{"proxy": {"use_proxy": true, "http_proxy": "...", "socks_proxy": "..."}}`.
    // Both endpoints are required when ticked, because each sink uses a different one — ntfy,
    // webhook and Telegram speak HTTP.
    if let Some(proxy) = changes.get("proxy") {
        let on = proxy.get("use_proxy").and_then(|v| v.as_bool()).unwrap_or(false);
        let field = |k: &str| {
            proxy
                .get(k)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string()
        };
        if on {
            let missing: Vec<&str> = [("http_proxy", field("http_proxy")), ("socks_proxy", field("socks_proxy"))]
                .into_iter()
                .filter(|(_, v)| v.is_empty())
                .map(|(k, _)| k)
                .collect();
            if !missing.is_empty() {
                return Err(format!(
                    "the proxy is on, so both endpoints are required: {} is empty",
                    missing.join(" and ")
                ));
            }
        }
        text = write_proxy(&text, on, &field("http_proxy"), &field("socks_proxy"));
        note(&mut changed, "proxy");
    }

    if let Some(sink) = changes.get("sink") {
        let kind = sink.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        if !crate::config::SINK_TYPES.contains(&kind) && !sink.is_null() {
            return Err(format!(
                "unknown sink type {kind:?}; expected one of {}",
                crate::config::SINK_TYPES.join(", ")
            ));
        }
        let before = text.clone();
        text = write_sink(&text, kind, sink);
        if before != text {
            note(&mut changed, "sink");
        }
    }

    // The head's name, learned by a tail from its answers. Written at the top level, which is what
    // `config` reads, so it survives the restart that would otherwise forget who the head was.
    if let Some(v) = changes.get("head_name").and_then(|x| x.as_str()) {
        let before = text.clone();
        text = set_top_level(&text, "head_name", &format!("{v:?}"));
        if before != text {
            note(&mut changed, "head_name");
        }
    }

    if let Some(v) = changes.get("node_id").and_then(|x| x.as_str()) {
        let before = text.clone();
        text = set_in_section(&text, "node", "id", &format!("{v:?}")).0;
        if before != text {
            note(&mut changed, "node.id");
        }
    }
    if let Some(v) = changes.get("listen").and_then(|x| x.as_bool()) {
        // Must be `[serve] enabled`, not a top-level `serve = …`: the file already has a `[serve]`
        // table for bind/port, and a bare `serve =` beside it is a duplicate key that TOML refuses,
        // taking the whole config — and the node — down with it.
        let before = text.clone();
        text = set_in_section(&text, "serve", "enabled", if v { "true" } else { "false" }).0;
        if before != text {
            note(&mut changed, "serve.enabled");
        }
    }
    if let Some(v) = changes.get("bind").and_then(|x| x.as_str()) {
        let v = v.trim();
        // A bind address that is not an address takes the dashboard down on the next restart, and
        // the only way back is a shell on the machine. Refuse anything that cannot parse.
        let valid = matches!(v, "0.0.0.0" | "::")
            || v.parse::<std::net::IpAddr>().is_ok()
            || v.eq_ignore_ascii_case("localhost");
        if !valid {
            return Err(format!(
                "{v:?} is not an address to listen on; use 127.0.0.1, 0.0.0.0, or this machine's IP"
            ));
        }
        let before = text.clone();
        text = set_in_section(&text, "serve", "bind", &format!("{v:?}")).0;
        if before != text {
            note(&mut changed, "serve.bind");
        }
    }
    if let Some(v) = changes.get("port").and_then(|x| x.as_u64()) {
        let before = text.clone();
        text = set_in_section(&text, "serve", "port", &v.to_string()).0;
        if before != text {
            note(&mut changed, "serve.port");
        }
    }
    if let Some(v) = changes.get("report_port").and_then(|x| x.as_u64()) {
        let before = text.clone();
        text = set_in_section(&text, "serve", "report_port", &v.to_string()).0;
        if before != text {
            note(&mut changed, "serve.report_port");
        }
    }
    if let Some(v) = changes.get("report_to").and_then(|x| x.as_str()) {
        let before = text.clone();
        // A bare empty value is not valid TOML and makes the whole file unreadable, which then
        // looks like "the node will not start" with no hint why.
        let value = format!("{v:?}");
        text = set_top_level(&text, "report_to", &value);
        if before != text {
            note(&mut changed, "report_to");
        }
    }
    // Host alerts. A number removes nothing an operator wrote; an empty string or null clears the
    // key, which is how someone turns disk alerting back off from the UI.
    for key in ["disk_alert_pct", "disk_clear_pct"] {
        if let Some(v) = changes.get(key) {
            let before = text.clone();
            match v.as_u64() {
                Some(n) if (1..=100).contains(&n) => {
                    text = set_top_level(&text, key, &n.to_string());
                }
                _ => {
                    text = remove_key(&text, key);
                }
            }
            if text != before {
                note(&mut changed, key);
            }
        }
    }
    // `[backup.drive] enabled` is a nested key, so it is written into the table rather than at the
    // top level. Turning it on never starts an upload by itself; the nightly rule still has to fire.
    // The operator's own OAuth client. Written into `[backup.drive]` beside `enabled`, because that
    // is where the reader already looks for it.
    for (key, field) in [("drive_client_id", "client_id"), ("drive_client_secret", "client_secret")] {
        if let Some(v) = changes.get(key).and_then(|x| x.as_str()) {
            let before = text.clone();
            text = set_drive_key(&text, field, v.trim());
            if text != before {
                note(&mut changed, key);
            }
        }
    }

    // Quiet hours: the whole set at once, because a schedule is a list and merging a list by key is
    // how two windows silently become one.
    if let Some(v) = changes.get("quiet").and_then(|x| x.as_array()) {
        let before = text.clone();
        let mut blocks = Vec::new();
        for w in v {
            let start = w.get("start").and_then(|x| x.as_str()).unwrap_or("").trim();
            let end = w.get("end").and_then(|x| x.as_str()).unwrap_or("").trim();
            // Refuse rather than write something the reader would reject at boot.
            crate::quiet::parse_time(start).map_err(|e| format!("quiet start: {e}"))?;
            crate::quiet::parse_time(end).map_err(|e| format!("quiet end: {e}"))?;
            if start == end {
                return Err("a quiet window cannot start and end at the same time".into());
            }
            let mut block = format!("[[quiet]]\nstart = \"{start}\"\nend = \"{end}\"\n");
            if let Some(ids) = w.get("id").and_then(|x| x.as_str()).filter(|s| !s.trim().is_empty()) {
                block.push_str(&format!("id = \"{}\"\n", ids.trim()));
            }
            if let Some(label) = w.get("label").and_then(|x| x.as_str()).filter(|s| !s.trim().is_empty()) {
                block.push_str(&format!("label = \"{}\"\n", label.trim()));
            }
            if let Some(days) = w.get("days").and_then(|x| x.as_array()) {
                let names: Vec<String> = days
                    .iter()
                    .filter_map(|d| d.as_u64().map(|n| n as usize))
                    .filter(|n| *n < 7)
                    .map(|n| format!("\"{}\"", DAY_KEYS[n]))
                    .collect();
                if !names.is_empty() {
                    block.push_str(&format!("days = [{}]\n", names.join(", ")));
                }
            }
            blocks.push(block);
        }
        text = replace_quiet_blocks(&text, &blocks);
        if text != before {
            note(&mut changed, "quiet");
        }
    }

    if let Some(v) = changes.get("drive_enabled").and_then(|x| x.as_bool()) {
        // Refused here, not only in the page: a nightly schedule with no OAuth client is a promise
        // that cannot be kept, and the checkbox used to keep it anyway.
        if v && !drive_client_is_set(&text) {
            return Err("drive_enabled: add an OAuth client id and secret before turning backups on".into());
        }
        let before = text.clone();
        text = set_drive_enabled(&text, v);
        if text != before {
            note(&mut changed, "drive_enabled");
        }
    }

    // The Portainer URL and key location travel together: a token file without a URL is meaningless,
    // and the key file is written by the caller before this runs.
    if let Some(url) = changes.get("portainer_url").and_then(|x| x.as_str()) {
        let token_file = changes
            .get("portainer_token_file")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        let before = text.clone();
        text = set_portainer(&text, url.trim(), token_file.trim());
        if text != before {
            note(&mut changed, "portainer");
        }
    }

    if let Some(v) = changes.get("cert_alert").and_then(|x| x.as_bool()) {
        let before = text.clone();
        text = set_top_level(&text, "cert_alert", if v { "true" } else { "false" });
        if text != before {
            note(&mut changed, "cert_alert");
        }
    }

    if let Some(v) = changes.get("poll_interval").and_then(|x| x.as_u64()) {
        // Refused here too, so a bad value cannot enter the file from the GUI even if the interface
        // stops checking. The sentence is the same one the loader uses.
        let v = crate::config::check_poll_interval(v)
            .map_err(|e| format!("poll_interval: {e}"))?;
        let before = text.clone();
        text = set_top_level(&text, "poll_interval", &v.to_string());
        if before != text {
            note(&mut changed, "poll_interval");
        }
    }

    if changed.is_empty() {
        return Ok(changed);
    }
    // Never let an unparseable file reach disk. Nothing exits at startup any more, so this is no
    // longer about spin loops: a config the loader cannot read leaves the node with no settings at
    // all, and the operator's only way back in is editing the file by hand.
    write_checked(path, &text)?;
    Ok(changed)
}

/// Add a `[[service]]` block. Appending is safe: every service is its own table.
///
/// The id is checked against the file first, because two blocks with one id make the whole config
/// fail to parse — and that failure would take the dashboard down on the next reload, not here.
/// A service the operator described themselves, rather than one the catalog ships.
///
/// Two rules differ from `add_service`, and both are deliberate:
///
/// * **No name uniqueness.** A catalog entry is a claim about a known product, and two cards reading
///   "Sonarr" are indistinguishable. A custom entry is the operator's own thing; if they call two of
///   them "My Blog" that is their business, and the port on the card tells them apart.
/// * **No signature required.** `catalog::parse` refuses an unsigned `http` entry because a shipped
///   entry claiming a default port must prove identity. Here there is no default port: the operator
///   typed the port after looking at their own machine. The burden of it being the right service is
///   theirs, and the card says `no signature` so the weaker check is visible rather than implied.
///
/// A custom http entry with no signature is given `expect_status = "200-299"`, because with nothing
/// else to go on the status code is the only evidence that this is a monitor and not a port sweep.
pub fn add_custom_service(
    path: &Path,
    name: &str,
    port: u16,
    path_part: &str,
    contains: &str,
) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("a custom service needs a name".into());
    }
    if port == 0 {
        return Err("a custom service needs a port".into());
    }
    let path_part = {
        let p = path_part.trim();
        if p.is_empty() {
            "/".to_string()
        } else if p.starts_with('/') {
            p.to_string()
        } else {
            format!("/{p}")
        }
    };
    let contains = contains.trim();

    let text = std::fs::read_to_string(path).unwrap_or_default();
    // The id is derived, then suffixed until unique. `service_ids_in` is the same walk the catalog
    // path uses, so a custom id can never collide with a shipped one.
    let base = slug(name);
    let existing = service_ids_in(&text);
    let mut id = base.clone();
    let mut n = 2;
    while existing.iter().any(|x| x == &id) {
        id = format!("{base}-{n}");
        n += 1;
    }

    let mut block = vec![
        "[[service]]".to_string(),
        format!("id = \"{id}\""),
        format!("name = {}", toml_string(name)),
        "group = \"Custom\"".to_string(),
        "probe = \"http\"".to_string(),
        // Loopback, like every shipped entry and every discovered one. A `{host}` placeholder
        // used to be written here and nothing ever substituted it, so a custom check could only
        // ever report "host not found".
        format!("target = {}", toml_string(&format!("http://127.0.0.1:{port}{path_part}"))),
        format!("ports = \"{port}\""),
    ];
    if contains.is_empty() {
        // Nothing to verify against, so the status code becomes the check.
        block.push("expect_status = \"200-299\"".to_string());
    } else {
        block.push(format!("contains = {}", toml_string(contains)));
    }
    let block = block.join("\n");

    let mut out = text.clone();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push('\n');
    out.push_str(block.trim_end());
    out.push('\n');
    write_checked(path, &out)?;
    Ok(id)
}

/// A push monitor: the operator's script calls a URL, and the absence of that call is the failure.
///
/// This is the inverse of every other probe. Nothing is dialled; the beat is the evidence. It is the
/// only way to watch a cron job, a systemd timer or a script on a machine where nothing can be
/// installed, and it is a stronger signal than `process` because "the job ran and said so" beats "a
/// process exists".
pub fn add_push_service(
    path: &Path,
    name: &str,
    interval_s: i64,
    grace_s: i64,
) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("a push monitor needs a name".into());
    }
    if !(60..=604_800).contains(&interval_s) {
        return Err("the beat interval must be between 1 minute and 7 days".into());
    }
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let base = slug(name);
    let existing = service_ids_in(&text);
    let mut id = base.clone();
    let mut n = 2;
    while existing.iter().any(|x| x == &id) {
        id = format!("{base}-{n}");
        n += 1;
    }
    let block = [
        "[[service]]".to_string(),
        format!("id = \"{id}\""),
        format!("name = {}", toml_string(name)),
        "group = \"Custom\"".to_string(),
        "probe = \"push\"".to_string(),
        format!("max_age_s = {interval_s}"),
        format!("timeout = {}", grace_s.max(0) as f64),
    ]
    .join("\n");

    let mut out = text.clone();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push('\n');
    out.push_str(block.trim_end());
    out.push('\n');
    write_checked(path, &out)?;
    Ok(id)
}

/// `My Blog!` becomes `my-blog`, for an id a human can read in the config file.
pub fn slugify(s: &str) -> String { slug(s) }

fn slug(s: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    let trimmed = out.trim_end_matches('-').to_string();
    if trimmed.is_empty() { "custom".to_string() } else { trimmed }
}

pub fn add_service(path: &Path, block: &str, id: &str) -> Result<(), String> {
    if id.trim().is_empty() {
        return Err("a service needs an id".into());
    }
    let text = std::fs::read_to_string(path).unwrap_or_default();
    if service_ids_in(&text).iter().any(|x| x == id) {
        return Err(format!("a service with id {id:?} already exists"));
    }
    // An id is what the code keys on; a display name is what the operator reads. Adding the
    // catalog's `hermes` to a dashboard already watching `hermes_api` gave two cards both labelled
    // "Hermes Agent", which is indistinguishable on screen. Refuse by name too, and say which id
    // already holds it so the answer is actionable rather than just "no".
    //
    // A suffixed id (`syncthing-8385`) is a deliberate second instance, so it is allowed the same
    // name: the cards are distinguishable by the port the operator asked for, and blocking it left
    // no way to watch two copies of anything.
    if let Some(name) = block_field(block, "name") {
        if let Some(existing) = service_with_name(&text, &name) {
            let is_second_instance = id.contains('-') && existing != id;
            if !is_second_instance {
                return Err(format!(
                    "a service already shows as {name:?} (id {existing:?}); rename it or remove that one first"
                ));
            }
        }
    }
    let mut out = text.clone();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push('\n');
    out.push_str(block.trim_end());
    out.push('\n');
    write_checked(path, &out)
}

/// Remove the `[[service]]` block whose `id` matches.
pub fn remove_service(path: &Path, id: &str) -> Result<(), String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();

    // Each block spans from its `[[service]]` header to the next header of any kind.
    let headers: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.trim().starts_with('['))
        .map(|(i, _)| i)
        .collect();

    for (n, &start) in headers.iter().enumerate() {
        if lines[start].trim() != "[[service]]" {
            continue;
        }
        let end = headers.get(n + 1).copied().unwrap_or(lines.len());
        let block_id = lines[start..end]
            .iter()
            .find_map(|l| {
                let t = l.trim();
                t.strip_prefix("id")
                    .and_then(|r| r.trim().strip_prefix('='))
                    .map(|v| v.trim().trim_matches('"').to_string())
            })
            .unwrap_or_default();
        if block_id != id {
            continue;
        }
        let mut skip = end;
        if skip < lines.len() && lines[skip].trim().is_empty() {
            skip += 1; // swallow one separator so removals do not leave gaps
        }
        let head = lines[..start].join("\n");
        let tail = lines[skip..].join("\n");
        let mut out = head;
        if !out.is_empty() && !tail.is_empty() {
            out.push('\n');
        }
        out.push_str(&tail);
        if !out.ends_with('\n') {
            out.push('\n');
        }
        return write_checked(path, &out);
    }
    Err(format!("no such service {id:?}"))
}

/// Set a `[[service]]` block's display name.
///
/// An empty name deletes the key rather than writing `name = ""`, so clearing it leaves the file as
/// clean as a freshly added block and the card falls back to the id.
///
/// The id is the identity and is never touched: it is what the ignore table, the database and every
/// report key on. Renaming the id would orphan that history.
pub fn rename_service(path: &Path, id: &str, name: &str) -> Result<String, String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let name = name.trim();
    let lines: Vec<&str> = text.lines().collect();
    let headers: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.trim().starts_with('['))
        .map(|(i, _)| i)
        .collect();

    for (n, &start) in headers.iter().enumerate() {
        if lines[start].trim() != "[[service]]" {
            continue;
        }
        let end = headers.get(n + 1).copied().unwrap_or(lines.len());
        let block_id = lines[start..end]
            .iter()
            .find_map(|l| {
                let t = l.trim();
                t.strip_prefix("id")
                    .and_then(|r| r.trim().strip_prefix('='))
                    .map(|v| v.trim().trim_matches('"').to_string())
            })
            .unwrap_or_default();
        if block_id != id {
            continue;
        }

        // Whether this block already carries a name decides everything: replacing in place and
        // inserting after the id are mutually exclusive, and doing both wrote the key twice.
        let has_name = lines[start..end].iter().any(|l| {
            l.trim()
                .split_once('=')
                .map(|(k, _)| k.trim() == "name")
                .unwrap_or(false)
        });

        let mut out: Vec<String> = lines[..start].iter().map(|s| s.to_string()).collect();
        for line in &lines[start..end] {
            let trimmed = line.trim();
            let is_name = trimmed
                .split_once('=')
                .map(|(k, _)| k.trim() == "name")
                .unwrap_or(false);
            if is_name {
                if !name.is_empty() {
                    out.push(format!("name = {}", toml_string(name)));
                }
                // Empty name: the line is dropped, restoring the id as the label.
                continue;
            }
            out.push(line.to_string());
            // No name key anywhere in this block: put it directly after the id, where a
            // hand-written block puts it, rather than at the end.
            if !name.is_empty()
                && !has_name
                && trimmed
                    .split_once('=')
                    .map(|(k, _)| k.trim() == "id")
                    .unwrap_or(false)
            {
                out.push(format!("name = {}", toml_string(name)));
            }
        }
        out.extend(lines[end..].iter().map(|s| s.to_string()));

        let mut joined = out.join("\n");
        if !joined.ends_with('\n') {
            joined.push('\n');
        }
        write_checked(path, &joined)?;
        return Ok(if name.is_empty() { id.to_string() } else { name.to_string() });
    }
    Err(format!("no such service {id:?}"))
}

/// Read one `key = "value"` from a config block.
fn block_field(block: &str, key: &str) -> Option<String> {
    block.lines().find_map(|l| {
        let t = l.trim();
        t.strip_prefix(key)
            .and_then(|r| r.trim_start().strip_prefix('='))
            .map(|v| v.trim().trim_matches('"').to_string())
            .filter(|v| !v.is_empty())
    })
}

/// The id of the existing service whose display name matches, if any.
pub fn service_with_name(text: &str, name: &str) -> Option<String> {
    let name = name.trim().to_lowercase();
    for block in text.split("[[service]]").skip(1) {
        if block_field(block, "name").map(|n| n.to_lowercase()) == Some(name.clone()) {
            return block_field(block, "id");
        }
    }
    None
}

/// Every `id` in a `[[service]]` block, so a duplicate can be refused before it breaks the config.
pub fn service_ids_in(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut in_service = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_service = t == "[[service]]";
            continue;
        }
        if in_service {
            if let Some(rest) = t.strip_prefix("id") {
                if let Some(v) = rest.trim().strip_prefix('=') {
                    ids.push(v.trim().trim_matches('"').to_string());
                }
            }
        }
    }
    ids
}

/// Path this GUI edits.
pub fn target(cfg: &crate::config::Config) -> PathBuf {
    cfg.path.clone().unwrap_or_else(crate::config::default_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_drive_toggle_is_written_into_its_own_table() {
        let before = "[node]\nid = \"n\"\n\n[serve]\nenabled = true\n";
        let on = set_drive_enabled(before, true);
        assert!(on.contains("[backup.drive]"), "{on}");
        assert!(on.contains("id = \"n\""), "the node id was disturbed");
        let twice = set_drive_enabled(&on, false);
        assert_eq!(twice.matches("[backup.drive]").count(), 1, "{twice}");
    }

    #[test]
    fn turning_drive_off_with_no_table_does_not_create_one() {
        let before = "[node]\nid = \"n\"\n";
        assert_eq!(set_drive_enabled(before, false), before);
    }

    #[test]
    fn a_key_inside_a_table_is_not_rewritten_as_a_top_level_one() {
        // `enabled` already exists under `[serve]`; a naive editor would set that one instead.
        let before = "[serve]\nenabled = true\n";
        let after = set_drive_enabled(before, true);
        assert!(after.contains("[backup.drive]"), "{after}");
        let serve_pos = after.find("[serve]").unwrap();
        let drive_pos = after.find("[backup.drive]").unwrap();
        assert!(serve_pos < drive_pos, "{after}");
        assert!(after[serve_pos..drive_pos].contains("enabled = true"), "{after}");
    }

    #[test]
    fn a_sink_block_round_trips_through_the_parser() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("c.toml");
        std::fs::write(&f, "poll_interval = 30\n").unwrap();

        let text = write_sink(
            &std::fs::read_to_string(&f).unwrap(),
            "ntfy",
            &serde_json::json!({
                "kind": "ntfy", "enabled": true, "url": "https://ntfy.example",
                "topic": "frog", "token_env": "", "use_proxy": false
            }),
        );
        assert!(text.contains("poll_interval = 30"), "top-level keys survive");
        std::fs::write(&f, &text).unwrap();

        let cfg = crate::config::load(Some(&f)).unwrap();
        assert_eq!(cfg.sinks.len(), 1);
        let s = &cfg.sinks[0];
        assert_eq!(s.kind, "ntfy");
        assert!(s.enabled);
        assert_eq!(s.url, "https://ntfy.example");
        assert_eq!(s.topic, "frog");
    }

    #[test]
    fn a_disabled_route_stays_disabled_and_its_neighbour_is_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("c.toml");
        std::fs::write(&f, "").unwrap();

        let text = write_sink(
            "",
            "ntfy",
            &serde_json::json!({ "kind": "ntfy", "enabled": true, "url": "https://n.example", "topic": "t" }),
        );
        let text = write_sink(
            &text,
            "webhook",
            &serde_json::json!({ "kind": "webhook", "enabled": false, "url": "https://w.example" }),
        );
        assert!(text.contains("enabled = false"), "{text}");
        std::fs::write(&f, &text).unwrap();

        // Editing ntfy must not resurrect the webhook.
        let text2 = write_sink(
            &std::fs::read_to_string(&f).unwrap(),
            "ntfy",
            &serde_json::json!({ "kind": "ntfy", "url": "https://changed.example" }),
        );
        std::fs::write(&f, &text2).unwrap();
        let cfg = crate::config::load(Some(&f)).unwrap();
        let hook = cfg.sinks.iter().find(|s| s.kind == "webhook").unwrap();
        assert!(!hook.enabled, "a disabled route must survive its neighbour being edited");
        assert_eq!(hook.url, "https://w.example", "and keep its fields");
        let n = cfg.sinks.iter().find(|s| s.kind == "ntfy").unwrap();
        assert_eq!(n.url, "https://changed.example");
        assert_eq!(n.topic, "t", "unset fields keep what they had");
    }

    #[test]
    fn clearing_a_route_removes_only_that_block() {
        let text = write_sink(
            "",
            "ntfy",
            &serde_json::json!({ "kind": "ntfy", "url": "https://n.example", "topic": "t" }),
        );
        let text = write_sink(
            &text,
            "webhook",
            &serde_json::json!({ "kind": "webhook", "url": "https://w.example" }),
        );
        let cleared = write_sink(&text, "ntfy", &serde_json::Value::Null);

        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("c.toml");
        std::fs::write(&f, &cleared).unwrap();
        let cfg = crate::config::load(Some(&f)).unwrap();
        assert_eq!(cfg.sinks.len(), 1);
        assert_eq!(cfg.sinks[0].kind, "webhook");
    }

    #[test]
    fn a_comment_survives_an_edit() {
        // This is the whole reason the module is line surgery instead of a TOML round-trip.
        let before = "# my notes\nnode_id = \"local\"\n\n[serve]\n# why this port\nport = 8770\n";
        let after = set_top_level(before, "poll_interval", "60");
        assert!(after.contains("# my notes"), "dropped a top-level comment");
        assert!(after.contains("# why this port"), "dropped a section comment");
        assert!(after.contains("poll_interval = 60"));
    }

    #[test]
    fn an_existing_key_is_replaced_not_duplicated() {
        let before = "[serve]\nport = 8770\nbind = \"127.0.0.1\"\n";
        let (after, ok) = set_in_section(before, "serve", "port", "9000");
        assert!(ok);
        assert_eq!(after.matches("port = ").count(), 1, "key duplicated: {after}");
        assert!(after.contains("port = 9000"));
        assert!(after.contains("bind = \"127.0.0.1\""), "clobbered a neighbour");
    }

    fn tmpfile(body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, body).unwrap();
        (dir, p)
    }

    #[test]
    fn a_service_can_be_added_and_removed() {
        let body = "poll_interval = 30\n\n[node]\nid = \"local\"\n\n[[service]]\nid = \"keepme\"\nprobe = \"tcp\"\ntarget = \"127.0.0.1:22\"\n";
        let (_d, p) = tmpfile(body);
        add_service(&p, "[[service]]\nid = \"newone\"\nprobe = \"tcp\"\ntarget = \"127.0.0.1:99\"", "newone")
            .expect("adding must succeed");
        let after = std::fs::read_to_string(&p).unwrap();
        assert_eq!(service_ids_in(&after), vec!["keepme", "newone"]);

        remove_service(&p, "newone").expect("removing must succeed");
        let after = std::fs::read_to_string(&p).unwrap();
        assert_eq!(service_ids_in(&after), vec!["keepme"], "wrong block removed: {after}");
        assert!(after.contains("[node]"), "removal ate the node table: {after}");
    }

    #[test]
    fn a_duplicate_display_name_is_refused() {
        // Two cards both labelled "Hermes Agent" are indistinguishable on screen even though their
        // ids differ, so a name collision is refused the same way an id collision is.
        let body = "[[service]]\nid = \"hermes_api\"\nname = \"Hermes Agent\"\nprobe = \"http\"\ntarget = \"http://127.0.0.1:9119/\"\n";
        let (_d, p) = tmpfile(body);
        let block = "[[service]]\nid = \"hermes\"\nname = \"Hermes Agent\"\nprobe = \"http\"\ntarget = \"http://127.0.0.1:9119/\"";
        let err = add_service(&p, block, "hermes").unwrap_err();
        assert!(err.contains("hermes_api"), "the error must name the id already using it: {err}");
        // And nothing was appended.
        assert_eq!(service_ids_in(&std::fs::read_to_string(&p).unwrap()), vec!["hermes_api"]);
    }

    #[test]
    fn a_second_instance_is_allowed_the_same_display_name() {
        // Two sonarrs on two ports are two services; refusing the name made the second one
        // impossible to add at all.
        let body = "[[service]]\nid = \"sonarr\"\nname = \"Sonarr\"\nprobe = \"tcp\"\ntarget = \"127.0.0.1:8989\"\n";
        let (_d, p) = tmpfile(body);
        let second = "[[service]]\nid = \"sonarr-8990\"\nname = \"Sonarr\"\nprobe = \"tcp\"\ntarget = \"127.0.0.1:8990\"\n";
        assert!(
            add_service(&p, second, "sonarr-8990").is_ok(),
            "a suffixed id is a deliberate second instance"
        );
        assert_eq!(service_ids_in(&std::fs::read_to_string(&p).unwrap()).len(), 2);
    }

    #[test]
    fn renaming_a_service_sets_replaces_and_clears_the_name() {
        let (_d, f) = tmpfile(
            "[[service]]\nid = \"nginx\"\nprobe = \"http\"\ntarget = \"127.0.0.1:80\"\n\n\
             [[service]]\nid = \"ntfy\"\nname = \"Ntfy\"\nprobe = \"http\"\ntarget = \"127.0.0.1:2586\"\n",
        );

        // A block with no name key gains one, immediately after the id.
        assert_eq!(rename_service(&f, "nginx", "Nginx").unwrap(), "Nginx");
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(text.contains("id = \"nginx\"\nname = \"Nginx\""), "{text}");
        // and the neighbouring block is untouched
        assert!(text.contains("name = \"Ntfy\""), "{text}");

        // An existing name is replaced, not duplicated.
        rename_service(&f, "ntfy", "Notifications").unwrap();
        let text = std::fs::read_to_string(&f).unwrap();
        assert_eq!(
            text.matches("name = ").count(),
            2,
            "a rename must replace the key, not add a second one:\n{text}"
        );
        assert!(text.contains("name = \"Notifications\""), "{text}");
        assert!(!text.contains("Ntfy"), "{text}");

        // Clearing deletes the key, so the card falls back to the id.
        assert_eq!(rename_service(&f, "nginx", "  ").unwrap(), "nginx");
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(!text.contains("name = \"Nginx\""), "{text}");
        // The file still parses, which is the thing a hand-edited config usually fails at.
        let cfg = crate::config::load(Some(&f)).unwrap();
        assert_eq!(cfg.services.len(), 2);
        assert_eq!(cfg.services[0].name, "nginx", "an absent name falls back to the id");
        assert_eq!(cfg.services[1].name, "Notifications");
    }

    #[test]
    fn an_unknown_id_is_refused_rather_than_silently_writing_nothing() {
        let (_d, f) = tmpfile("[[service]]\nid = \"a\"\nprobe = \"tcp\"\ntarget = \"127.0.0.1:1\"\n");
        assert!(rename_service(&f, "nope", "X").is_err());
    }

    #[test]
    fn a_duplicate_id_is_refused_before_it_corrupts_the_file() {
        let body = "[[service]]\nid = \"dup\"\nprobe = \"tcp\"\ntarget = \"127.0.0.1:1\"\n";
        let (_d, p) = tmpfile(body);
        let err = add_service(&p, "[[service]]\nid = \"dup\"", "dup").unwrap_err();
        assert!(err.contains("already exists"), "got {err}");
        // And the file is untouched, so it still parses.
        assert_eq!(service_ids_in(&std::fs::read_to_string(&p).unwrap()), vec!["dup"]);
    }

    #[test]
    fn removing_the_last_block_leaves_a_valid_file() {
        let body = "poll_interval = 30\n\n[[service]]\nid = \"only\"\nprobe = \"tcp\"\ntarget = \"x\"\n";
        let (_d, p) = tmpfile(body);
        remove_service(&p, "only").unwrap();
        let after = std::fs::read_to_string(&p).unwrap();
        assert!(!after.contains("[[service]]"));
        assert!(after.contains("poll_interval = 30"), "lost the top level: {after}");
    }

    #[test]
    fn a_missing_section_is_created() {
        let (after, ok) = set_in_section("node_id = \"x\"\n", "serve", "port", "8770");
        assert!(ok);
        assert!(after.contains("[serve]"));
        assert!(after.contains("port = 8770"));
    }

    #[test]
    fn a_key_missing_from_an_existing_section_lands_inside_it() {
        // The failure this guards: appending after the last line of [serve] puts the key under
        // whichever section happens to come next.
        let before = "[serve]\nport = 8770\n\n[service]\nid = \"ssh\"\n";
        let (after, _) = set_in_section(before, "serve", "report_port", "8771");
        let serve_at = after.find("[serve]").unwrap();
        let service_at = after.find("[service]").unwrap();
        let key_at = after.find("report_port").unwrap();
        assert!(key_at > serve_at && key_at < service_at, "key landed in the wrong section: {after}");
    }
}

#[cfg(test)]
mod proxy_tab_tests {
    use super::*;

    fn scratch(name: &str, body: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("of-proxy-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.toml");
        std::fs::write(&p, body).unwrap();
        (dir, p)
    }

    #[test]
    fn one_proxy_reaches_every_route() {
        let (dir, p) = scratch(
            "fanout",
            "poll_interval = 30\n\n[[sink]]\ntype = \"ntfy\"\ntopic = \"x\"\n\n\
             [[sink]]\ntype = \"telegram\"\nchat_id = \"1\"\n",
        );
        let set = serde_json::json!({"proxy": {"use_proxy": true,
            "http_proxy": "192.0.2.10:8080", "socks_proxy": "192.0.2.10:1080"}});
        apply(&p, &set).unwrap();

        let text = std::fs::read_to_string(&p).unwrap();
        // Both routes carry both endpoints and the switch.
        assert_eq!(text.matches("use_proxy = true").count(), 2, "{text}");
        assert_eq!(text.matches("http_proxy = \"192.0.2.10:8080\"").count(), 2, "{text}");
        assert_eq!(text.matches("socks_proxy = \"192.0.2.10:1080\"").count(), 2, "{text}");
        // Nothing else was disturbed.
        assert!(text.contains("poll_interval = 30"));
        assert!(text.contains("topic = \"x\""));
        assert!(text.contains("chat_id = \"1\""));

        // Turning it off clears the switch everywhere but keeps the endpoints, so switching back on
        // needs no retyping.
        let off = serde_json::json!({"proxy": {"use_proxy": false,
            "http_proxy": "192.0.2.10:8080", "socks_proxy": "192.0.2.10:1080"}});
        apply(&p, &off).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert_eq!(text.matches("use_proxy = false").count(), 2, "{text}");
        assert_eq!(text.matches("use_proxy = true").count(), 0, "{text}");
        assert_eq!(text.matches("socks_proxy").count(), 2, "{text}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_proxy_on_without_both_endpoints_is_refused() {
        let (dir, p) = scratch("required", "[[sink]]\ntype = \"ntfy\"\n");

        let both = serde_json::json!({"proxy": {"use_proxy": true,
            "http_proxy": "", "socks_proxy": ""}});
        let e = apply(&p, &both).unwrap_err();
        assert!(e.contains("http_proxy") && e.contains("socks_proxy"), "{e}");

        let one = serde_json::json!({"proxy": {"use_proxy": true,
            "http_proxy": "192.0.2.10:8080", "socks_proxy": "   "}});
        let e = apply(&p, &one).unwrap_err();
        assert!(e.contains("socks_proxy") && !e.contains("http_proxy is empty"), "{e}");

        // Off needs neither, and must not error.
        let off = serde_json::json!({"proxy": {"use_proxy": false,
            "http_proxy": "", "socks_proxy": ""}});
        assert!(apply(&p, &off).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod proxy_roundtrip_tests {
    use super::*;

    #[test]
    fn a_saved_proxy_endpoint_survives_a_rewrite_and_a_reload() {
        let cfg = "[[sink]]\ntype = \"ntfy\"\nenabled = true\nurl = \"https://ntfy.example\"\ntopic = \"t\"\n";
        let fields = serde_json::json!({
            "enabled": true,
            "use_proxy": true,
            "http_proxy": "192.0.2.10:8080",
            "socks_proxy": "192.0.2.10:1080",
        });
        let out = write_sink(cfg, "ntfy", &fields);
        assert!(out.contains("use_proxy = true"), "{out}");
        assert!(out.contains("http_proxy = \"192.0.2.10:8080\""), "{out}");
        assert!(out.contains("socks_proxy = \"192.0.2.10:1080\""), "{out}");

        // And it must read back through the real parser, or the GUI would show an empty box.
        let dir = std::env::temp_dir().join(format!("of-proxy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.toml");
        std::fs::write(&p, format!("{out}\n")).unwrap();
        let loaded = crate::config::load(Some(&p)).unwrap();
        let s = &loaded.sinks[0];
        assert!(s.use_proxy);
        assert_eq!(s.http_proxy, "192.0.2.10:8080");
        assert_eq!(s.socks_proxy, "192.0.2.10:1080");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A control character reaches these fields through JSON `\u0000` escapes, and TOML forbids
    /// them raw: one in a name used to write a config the loader then refused.
    #[test]
    fn a_control_character_in_a_name_still_parses() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("c.toml");
        std::fs::write(&f, "").unwrap();
        add_custom_service(&f, "bell\u{7}name", 8770, "/api/health", "ok\u{0}end").unwrap();
        let cfg = crate::config::load(Some(&f)).expect("the block must parse");
        let svc = cfg.services.iter().find(|s| s.id.starts_with("bell")).expect("present");
        assert!(svc.name.contains('\u{7}'), "the character survives: {:?}", svc.name);
    }

    /// The path is interpolated into a URL inside a TOML string, so it needs the same quoting.
    #[test]
    fn an_awkward_path_still_parses() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("c.toml");
        std::fs::write(&f, "").unwrap();
        add_custom_service(&f, "Awkward", 8770, "/a\"b\\c", "").unwrap();
        let cfg = crate::config::load(Some(&f)).expect("the block must parse");
        let svc = cfg.services.iter().find(|s| s.id == "awkward").expect("present");
        assert!(svc.target.ends_with("/a\"b\\c"), "{:?}", svc.target);
    }

    /// A backslash in a free-text field used to write invalid TOML and take the whole config with it.
    #[test]
    fn a_backslash_in_a_custom_name_still_parses() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("c.toml");
        std::fs::write(&f, "").unwrap();
        add_custom_service(&f, "Back\\up \"quoted\"", 8770, "/api/health", "C:\\tools\\sig").unwrap();
        let cfg = crate::config::load(Some(&f)).expect("the block must parse");
        let svc = cfg.services.iter().find(|s| s.id.starts_with("back")).expect("service present");
        assert!(svc.name.contains('\\'), "the backslash survives: {:?}", svc.name);
        assert!(svc.contains.contains("\\tools"), "{:?}", svc.contains);
    }

    /// A block that does not parse is refused instead of written, so the file never breaks.
    #[test]
    fn an_unparseable_block_is_refused_and_the_file_is_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("c.toml");
        std::fs::write(&f, "[[service]]\nid = \"ok\"\nprobe = \"tcp\"\ntarget = \"127.0.0.1:1\"\n").unwrap();
        let before = std::fs::read_to_string(&f).unwrap();
        let err = add_service(&f, "[[service]]\nid = \"broken\"\nname = \"back\\up\"", "broken").unwrap_err();
        assert!(err.contains("does not parse"), "got: {err}");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), before);
    }

    #[test]
    fn a_custom_http_check_targets_loopback_not_a_placeholder() {
        // `{host}` was written here and never substituted anywhere, so the probe dialled a host
        // literally named "{host}" and answered "host not found" for ever.
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("c.toml");
        std::fs::write(&f, "").unwrap();
        add_custom_service(&f, "my check", 8770, "/api/health", "ok").unwrap();
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(text.contains("http://127.0.0.1:8770/api/health"), "{text}");
        assert!(!text.contains("{host}"), "{text}");
        let cfg = crate::config::load(Some(&f)).expect("the block parses");
        let svc = cfg.services.iter().find(|s| s.id == "my-check").expect("service present");
        assert_eq!(svc.target, "http://127.0.0.1:8770/api/health");
    }

    #[test]
    fn an_unused_proxy_leaves_the_block_clean() {
        let cfg = "[[sink]]\ntype = \"ntfy\"\nenabled = true\nurl = \"https://ntfy.example\"\ntopic = \"t\"\n";
        let out = write_sink(cfg, "ntfy", &serde_json::json!({ "enabled": true, "use_proxy": false }));
        assert!(!out.contains("http_proxy"), "{out}");
        assert!(!out.contains("socks_proxy"), "{out}");
        assert!(out.contains("use_proxy = false"), "{out}");
    }
}
