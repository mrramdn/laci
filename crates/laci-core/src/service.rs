//! Application actions shared by IPC and MCP.
use crate::{
    Result, activity, agents, assistant, config, create, env::Env, files, ops, paths, platform, readers, reports, scan,
    sidecar, storage,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

pub fn string<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}
pub fn array(value: &Value) -> Vec<Value> {
    value.as_array().cloned().unwrap_or_default()
}
/// App key, Settings label and built-in default.
const APPS: [(&str, &str, &str); 3] = [
    ("terminal", "Terminal app", platform::DEFAULT_APPS.terminal),
    ("editor", "Editor", platform::DEFAULT_APPS.editor),
    ("files", "File manager", platform::DEFAULT_APPS.files),
];
fn settings_detail(env: &Env, before: &Value, after: &Value) -> String {
    let mut parts = vec![];
    let roots = |c: &Value| -> Vec<String> {
        array(&c["roots"])
            .iter()
            .filter_map(Value::as_str)
            .map(|s| paths::tilde(&paths::expand(s, &env.home), &env.home))
            .collect()
    };
    let (old, new) = (roots(before), roots(after));
    for (verb, list, other) in [("added", &new, &old), ("removed", &old, &new)] {
        let names: Vec<_> = list.iter().filter(|r| !other.contains(r)).cloned().collect();
        if !names.is_empty() {
            parts.push(format!("Folders: {verb} {}", names.join(", ")));
        }
    }
    for (key, label, fallback) in APPS {
        let (a, b) =
            (before["apps"][key].as_str().unwrap_or(fallback), after["apps"][key].as_str().unwrap_or(fallback));
        if a != b {
            parts.push(format!("{label}: {a} → {b}"));
        }
    }
    let target = |c: &Value| if c["terminalTarget"] == "external" { "external" } else { "built-in" };
    if target(before) != target(after) {
        parts.push(format!("Terminal: {} → {}", target(before), target(after)));
    }
    let archive = |c: &Value| {
        c["archiveDir"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|s| paths::tilde(&paths::expand(s, &env.home), &env.home))
    };
    if archive(before) != archive(after) {
        parts.push(format!("Archive folder: {}", archive(after).unwrap_or_else(|| "none".into())));
    }
    let reports = |c: &Value| {
        c["reportsDir"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|s| paths::tilde(&paths::expand(s, &env.home), &env.home))
    };
    if reports(before) != reports(after) {
        parts.push(format!("Reports folder: {}", reports(after).unwrap_or_else(|| "none".into())));
    }
    let catalog = agents::catalog(env);
    let (old, new) = (array(&before["presets"]), array(&after["presets"]));
    let tools: Vec<_> = new
        .iter()
        .filter(|p| !old.contains(p))
        .map(|p| (p, "on"))
        .chain(old.iter().filter(|p| !new.contains(p)).map(|p| (p, "off")))
        .map(|(id, state)| {
            let name = catalog.iter().find(|c| &c["id"] == id).map(|c| string(c, "name")).or(id.as_str());
            format!("{} {state}", name.unwrap_or("Unknown"))
        })
        .collect();
    if !tools.is_empty() {
        parts.push(format!("AI tools: {}", tools.join(", ")));
    }
    parts.join(" · ")
}
pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Work needed after a committed action. Full scans subsume the narrower refreshes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Refresh {
    pub full: bool,
    pub agents: bool,
    pub projects: BTreeSet<String>,
    pub watches: bool,
    /// Only the reports folder changed. Agent passes and full scans read it as well.
    pub reports: bool,
}
impl Refresh {
    pub fn full() -> Self {
        Self { full: true, watches: true, ..Self::default() }
    }
    pub fn agents() -> Self {
        Self { agents: true, ..Self::default() }
    }
    pub fn reports() -> Self {
        Self { reports: true, ..Self::default() }
    }
    pub fn needed(&self) -> bool {
        self.full || self.agents || self.reports || !self.projects.is_empty() || self.watches
    }
    pub fn merge(&mut self, other: Self) {
        self.full |= other.full;
        self.agents |= other.agents;
        self.reports |= other.reports;
        self.watches |= other.watches;
        self.projects.extend(other.projects);
        if self.full {
            self.agents = false;
            self.projects.clear();
        }
        if self.full || self.agents {
            self.reports = false;
        }
    }
    /// Returns the refreshed snapshot and whether discovery changed its project graph.
    pub fn read(&self, env: &Env, current: Option<Value>) -> Result<(Value, bool)> {
        let Some(mut snapshot) = current.filter(|_| !self.full) else {
            return scan::scan(env).map(|s| (s, true));
        };
        let mut topology = false;
        if self.agents {
            topology = scan::refresh_agents(env, &mut snapshot)?;
        } else if self.reports {
            crate::reports::attach(env, &mut snapshot);
        }
        if !topology {
            for id in &self.projects {
                if snapshot["nodes"].get(id).is_some() {
                    scan::refresh(env, &mut snapshot, id)?;
                }
            }
        }
        Ok((snapshot, topology))
    }
}

#[derive(Debug)]
pub struct RequestOutcome {
    pub value: Value,
    pub refresh: Refresh,
}

pub fn mutates(name: &str) -> bool {
    matches!(
        name,
        "meta"
            | "todo"
            | "notes"
            | "report/close"
            | "archive"
            | "restore"
            | "delete"
            | "move"
            | "apply"
            | "undo"
            | "log/undo"
            | "theme"
            | "design"
            | "updates"
            | "setup/save"
            | "new"
            | "new/template"
            | "new/recipe"
            | "connector/add"
            | "connector/remove"
            | "backup/restore"
            | "backup/move"
            | "backup/only"
            | "session/delete"
            | "session/keep"
            | "storage/free"
            | "proposal/dismiss"
            | "clean"
            | "secrets/keep-out"
    )
}

pub fn changes_history(name: &str) -> bool {
    matches!(
        name,
        "archive"
            | "restore"
            | "delete"
            | "move"
            | "apply"
            | "undo"
            | "log/undo"
            | "setup/save"
            | "new"
            | "connector/add"
            | "connector/remove"
            | "backup/restore"
            | "backup/move"
            | "session/delete"
            | "storage/free"
            | "secrets/keep-out"
    )
}

/// The actions that work on the copy of AI chats for a long while: `backup`, whose first run after 3.1 packs
/// gigabytes of logs, and `backup/move`, which can copy them to another drive. The desktop app runs them outside its
/// engine lock, [`Service::execute`] for the command line and tests; the change lock keeps every other change out
/// meanwhile either way.
pub fn runs_long(name: &str) -> bool {
    matches!(name, "backup" | "backup/move")
}

/// Whether the request `name` with the body `b` is one [`long_action`] runs: an action [`runs_long`] names, or an Undo
/// of a move of the copy of AI chats (`undo` by its journal, `log/undo` by its Log entry), which can copy the copy
/// back to another drive.
pub fn runs_long_request(env: &Env, name: &str, b: &Value) -> bool {
    if runs_long(name) {
        return true;
    }
    let journal = match name {
        "undo" => string(b, "id").to_owned(),
        "log/undo" => {
            let Some(entry) = activity::read_log(env, 2000).into_iter().find(|a| a["id"] == b["id"]) else {
                return false;
            };
            if entry["undo"]["type"] != "journal" {
                return false;
            }
            string(&entry["undo"], "id").to_owned()
        }
        _ => return false,
    };
    ops::is_copy_move(env, &journal)
}

/// Whether the long action `name` moves the copy of AI chats, which a change asked for meanwhile is told: a move of it,
/// or the Undo of one.
pub fn moves_copy(name: &str) -> bool {
    matches!(name, "backup/move" | "undo" | "log/undo")
}

/// Runs one of the actions [`runs_long_request`] tells. `snap` is the scan a backup copies the histories of. A move of
/// the copy that stopped part-way, finished first, is told in the Log then.
pub fn long_action(env: &Env, snap: &Value, name: &str, b: &Value, by: &str) -> Result<RequestOutcome> {
    let _long = ops::LongRun::start(env, moves_copy(name));
    match name {
        "undo" => Ok(RequestOutcome { value: undo_journal(env, string(b, "id"), by)?, refresh: Refresh::full() }),
        "log/undo" => Ok(RequestOutcome { value: undo_logged(env, string(b, "id"), by)?, refresh: Refresh::full() }),
        "backup" => {
            let auto = b["auto"] == true;
            // An automatic run is opt-in, at most hourly, and only when a session changed since the last one.
            if auto
                && (config::load(env)["autoBackup"] != true
                    || snap["backup"]["pending"] == 0
                    || files::age(string(&snap["backup"], "at")) < 1.0 / 24.0)
            {
                return Ok(RequestOutcome { value: json!({"skipped":true}), refresh: Refresh::default() });
            }
            let result = backup_run(env, snap, if auto { "auto" } else { by }, !auto)?;
            // The warning and the backup line on Today come from the agent pass.
            Ok(RequestOutcome { value: result, refresh: Refresh::agents() })
        }
        "backup/move" => {
            let moved = ops::move_backup(env, string(b, "dir"), b["fresh"] == true)?;
            if moved["settled"].is_object() {
                activity::record_journal(env, &moved["settled"], None, by);
            }
            activity::record_journal(env, &moved["journal"], None, by);
            let bytes = moved["bytes"].as_u64().unwrap_or_default();
            let value = json!({"journal":moved["journal"],"dest":paths::tilde(Path::new(string(&moved, "dest")), &env.home),
                "moved":moved["moved"],"bytes":bytes,"size":scan::bytes(bytes)});
            // The sessions only the copy holds are listed from where it is now.
            Ok(RequestOutcome { value, refresh: Refresh::agents() })
        }
        _ => Err(format!("Unknown action: {name}")),
    }
}

/// `undo`: takes back the change the journal `id` holds, told in the Log by `by`.
fn undo_journal(env: &Env, id: &str, by: &str) -> Result<Value> {
    // A move of the copy that stopped part-way and that this finished first is told, also when the Undo is then
    // refused.
    let mut settled = None;
    let undone = ops::undo_settling(env, id, &mut settled);
    if let Some(journal) = &settled {
        activity::record_journal(env, journal, None, by);
    }
    let j = undone?;
    let entry = activity::read_log(env, 300).into_iter().find(|e| e["journal"] == j["id"]);
    activity::record(
        env,
        json!({"by":by,"title":format!("Undid: {}",string(&j,"title")),"say":{"form":"undid"},"undoes":entry.map(|e|e["id"].clone()).unwrap_or_else(||json!(format!("j:{}",string(&j,"id"))))}),
    );
    let mut out = json!({"journal":j});
    // What the Undo left out is told with it.
    if let Some(warnings) = out["journal"].as_object_mut().and_then(|j| j.remove("warnings")) {
        out["warnings"] = warnings;
    }
    Ok(out)
}
/// `log/undo`: takes back the change the Log entry `id` tells, by `by`.
fn undo_logged(env: &Env, id: &str, by: &str) -> Result<Value> {
    let undone = activity::undo_activity(env, id, by)?;
    Ok(if undone["warnings"].is_array() { json!({"warnings":undone["warnings"]}) } else { json!({}) })
}

/// Copies the agent histories `snap` connects into the copy of AI chats, and tells the Log, by `by`, when it packed
/// the plain files of a copy from before 3.1, and when it copied something, or with `always` also that the copy is up
/// to date.
fn backup_run(env: &Env, snap: &Value, by: &str, always: bool) -> Result<Value> {
    let mut result = ops::backup_history(env, snap)?;
    if result["settled"].is_object() {
        activity::record_journal(env, &result["settled"], None, by);
    }
    // The first run after the upgrade packs the plain files of the copy: gigabytes freed, and nothing copied.
    let packing = &result["packing"];
    let packed = packing["files"].as_u64().unwrap_or_default();
    if packed > 0 {
        let (before, after) = (packing["before"].as_u64().unwrap_or_default(), packing["after"].as_u64().unwrap_or_default());
        let sizes = format!("{} → {}", scan::bytes(before), scan::bytes(after));
        let files = format!("{} file{}", grouped(packed), if packed == 1 { "" } else { "s" });
        activity::record(
            env,
            json!({"by":by,"title":format!("Compressed the agent history backup: {files}, {sizes}"),
                "say":{"form":"packedCopy","files":packed,"before":before,"after":after}}),
        );
        result["packing"]["said"] = json!(format!("Packed the copy of AI chats: {files}, {sizes}"));
    }
    let copied = result["copied"].as_u64().unwrap_or_default();
    result["size"] = json!(scan::bytes(result["bytes"].as_u64().unwrap_or_default()));
    result["dest"] = json!(paths::tilde(Path::new(string(&result, "dest")), &env.home));
    result["kept"] = json!(format!(
        "{} kept · {} in {}",
        scan::plural(result["sessions"].as_u64().unwrap_or_default(), "session"),
        scan::bytes(result["total"].as_u64().unwrap_or_default()),
        string(&result, "dest")
    ));
    if copied > 0 || always {
        // With projects chosen, the Log says it is about those, as `laci backup` does.
        let only = result["only"] == true;
        let title = match (copied, only) {
            (0, false) => "Agent history backup is up to date".to_owned(),
            (0, true) => "Agent history backup of the projects you chose is up to date".to_owned(),
            (_, false) => format!("Backed up {}", scan::plural(copied, "agent history file")),
            (_, true) => format!("Backed up {} of the projects you chose", scan::plural(copied, "agent history file")),
        };
        let mut say =
            if copied > 0 { json!({"form":"backedUp","files":copied}) } else { json!({"form":"backupUpToDate"}) };
        if only {
            say["only"] = json!(true);
        }
        activity::record(env, json!({"by":by,"title":title,"say":say,"detail":result["kept"]}));
    }
    Ok(result)
}

/// The Log's entry for a change of the projects the copy of AI chats takes, from `before` to `only` (`backup/only`),
/// of which `projects` are scanned projects. Undo takes back what the change did (`copy_choice::undone`).
fn chosen_entry(only: &Value, before: &Value, projects: usize, by: &str) -> Value {
    let (title, say) = match only["paths"].as_array() {
        None => ("History backup takes every project".to_owned(), json!({"form":"copyEveryProject"})),
        Some(list) => {
            let (folders, outside) = (list.len(), only["outside"] == true);
            // As the window says it: by projects, else by folders, else the chats outside every project, or none.
            let chosen = if projects > 0 {
                format!("{} you chose", scan::plural(projects as u64, "project"))
            } else {
                format!("{} you chose", scan::plural(folders as u64, "folder"))
            };
            // In Detailed's words, as its Log shows the title; Simple tells the parts in its own.
            let title = match (folders, outside) {
                (0, true) => "History backup takes only chats outside your projects".to_owned(),
                (0, false) => "History backup takes no project".to_owned(),
                (_, true) => format!("History backup takes only {chosen}, and chats outside your projects"),
                (_, false) => format!("History backup takes only {chosen}"),
            };
            (title, json!({"form":"copyChosen","folders":folders,"projects":projects,"outside":outside}))
        }
    };
    json!({"by":by,"title":title,"say":say,"key":"copyChoice","undo":{"type":"copyChoice","only":before,"after":only}})
}

/// The most of the window's last scan [`kept_scan`] reads.
const SNAPSHOT_BYTES: u64 = 128 * 1024 * 1024;
/// The folders and sessions of the last scan the window kept, which tell the chats of a project chosen for the copy of
/// AI chats from those of the group around it, and the folder each session is shown in, when `laci backup` runs
/// without a scan. Empty when there is no such scan.
fn kept_scan(env: &Env) -> (Value, Value) {
    // A scan of many projects is megabytes: more than `files::text` reads.
    files::read_limit(&env.cache_dir.join("snapshot-v2.json"), SNAPSHOT_BYTES)
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| v["home"] == env.home.to_string_lossy().as_ref())
        .map(|mut v| (v["snapshot"]["nodes"].take(), v["snapshot"]["sessions"].take()))
        .unwrap_or_else(|| (json!({}), json!([])))
}

/// `laci backup`: the backup "Back up now" makes, without the window and without a scan. It needs only the agents
/// Laci connects and their history folders; the change lock keeps it from running beside the window's. The Log
/// tells it, by `by`, only when it copied something, or packed the plain files a copy from before 3.1 holds. It runs
/// whether or not automatic backups are on: running it is the user's choice. Gives the lines the command prints.
pub fn backup_now(env: &Env, by: &str) -> Result<String> {
    let cfg = config::load(env);
    // With projects chosen for the copy, the last scan's folders tell their chats; without one, only the chosen
    // folders do, which copies more, never less.
    let (nodes, sessions) = if cfg["backupOnly"].is_object() { kept_scan(env) } else { (json!({}), json!([])) };
    let snap = json!({"connectors":crate::agents::connectors(env, &cfg),"nodes":nodes,"sessions":sessions});
    let _long = ops::LongRun::start(env, false);
    let result = backup_run(env, &snap, by, false)?;
    let copied = result["copied"].as_u64().unwrap_or_default();
    let only = if result["only"] == true { " of the projects you chose" } else { "" };
    let said = format!("Copied {}{only} · {}", scan::plural(copied, "file"), string(&result, "kept"));
    Ok(match result["packing"]["said"].as_str() {
        Some(packed) => format!("{packed}\n{said}"),
        None => said,
    })
}

/// `n` with its thousands apart, as people write a big number: "1,785".
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Adds a line to laci.log, where problems that stop nothing are told.
pub fn debug_log(env: &Env, message: &str) {
    use std::io::Write;
    let path = env.data_dir.join("laci.log");
    if sidecar::plain_path(&path).is_err() || files::private_dir(&env.data_dir).is_err() {
        return;
    }
    files::rotate_private(&path, &path.with_extension("log.1"), 1_048_576);
    if let Ok(mut file) = files::private_append(&path) {
        let _ = writeln!(file, "{} {message}", files::now());
    }
}

/// A check's name as the user sees it, for Log titles.
fn issue_name(code: &str) -> &str {
    match code {
        "no-remote" => "No remote",
        "no-commits" => "No commits yet",
        "dirty" => "Uncommitted changes",
        "unpushed" => "Commits not pushed",
        "diverged" => "Diverged",
        "behind" => "Behind remote",
        "stash" => "Forgotten stash",
        "no-git" => "Not under version control",
        "no-readme" => "No README",
        "template-readme" => "Template README",
        "stale-cwd" => "Old path in agent logs",
        "stalled" => "Stalled",
        "old-handoff" => "Old handoff",
        other => other,
    }
}

pub struct Service {
    pub env: Env,
    pub current: Option<Value>,
    notes_saved: HashMap<String, (Instant, String)>,
}
impl Service {
    pub fn new(env: Env) -> Self {
        let cached = files::text(&env.cache_dir.join("snapshot-v2.json"))
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .filter(|v| v["home"] == env.home.to_string_lossy().as_ref() && v["config"] == config::load(&env))
            .map(|v| v["snapshot"].clone());
        Self { env, current: cached, notes_saved: HashMap::new() }
    }
    pub fn snapshot(&mut self) -> Result<Value> {
        if let Some(s) = &self.current { Ok(s.clone()) } else { self.rescan() }
    }
    pub fn rescan(&mut self) -> Result<Value> {
        let snap = scan::scan(&self.env)?;
        self.cache_snapshot(&snap);
        self.current = Some(snap.clone());
        self.debug(&format!(
            "scanned {} projects in {} ms",
            snap["nodes"].as_object().map_or(0, |m| m.values().filter(|n| n["kind"] == "project").count()),
            snap["tookMs"]
        ));
        Ok(snap)
    }
    pub fn cache_snapshot(&self, snapshot: &Value) {
        let cached = json!({"home":self.env.home,"config":config::load(&self.env),"snapshot":snapshot});
        let _ = files::private_dir(&self.env.cache_dir);
        let _ = files::replace(&self.env.cache_dir.join("snapshot-v2.json"), cached.to_string().as_bytes());
    }
    pub fn debug(&self, message: &str) {
        debug_log(&self.env, message);
    }
    /// The scanned folder `id` names.
    pub fn node(&mut self, id: &str) -> Result<Value> {
        let snap = self.snapshot()?;
        snap["nodes"]
            .get(id)
            .cloned()
            .ok_or_else(|| "That folder is not in the last scan. Rescan and try again.".into())
    }
    pub fn place(&mut self, id: &str) -> Result<Value> {
        if let Ok(node) = self.node(id) {
            return Ok(node);
        }
        let path = paths::workspace_path(id, &self.env)?;
        if !path.is_dir() {
            return Err("That folder is gone".into());
        }
        Ok(json!({"path":path,"name":path.file_name().unwrap_or_default().to_string_lossy()}))
    }
    fn refreshed(&mut self, id: &str) -> Result<Value> {
        self.snapshot()?;
        scan::refresh_tasks(&self.env, self.current.as_mut().ok_or("No scan yet")?, id)
    }
    fn editable(&mut self, id: &str) -> Result<(Value, std::path::PathBuf)> {
        let node = self.node(id)?;
        let dir = paths::workspace_path(string(&node, "path"), &self.env)?;
        if let Some(exclude) = sidecar::exclude_file(&dir) {
            paths::workspace_path(&exclude.to_string_lossy(), &self.env)?;
            sidecar::plain_path(&exclude)?;
        }
        Ok((node, dir))
    }
    fn checkbox(&self, node: &Value, body: &Value, path: &Path) -> Result<sidecar::Checkbox> {
        let file = string(body, "file");
        let text = string(body, "text");
        match (body.get("occurrence"), body.get("count")) {
            (Some(occurrence), Some(count)) => {
                let occurrence = occurrence.as_u64().ok_or("Invalid checkbox occurrence")? as usize;
                let count = count.as_u64().ok_or("Invalid checkbox count")? as usize;
                return sidecar::checkbox_occurrence(path, text, occurrence, count);
            }
            (None, None) => {}
            _ => return Err("Invalid checkbox identity".into()),
        }
        let line = body["line"].as_u64().unwrap_or_default() as usize;
        let known = array(&node["tasks"])
            .into_iter()
            .filter(|task| task["file"] == file && task["text"] == text && task["kind"] == "check")
            .collect::<Vec<_>>();
        let occurrence = known
            .iter()
            .position(|task| line > 0 && task["line"].as_u64() == Some(line as u64))
            .or_else(|| (known.len() == 1).then_some(0))
            .ok_or("Couldn't identify that checkbox. Rescan and try again.")?;
        sidecar::checkbox_occurrence(path, text, occurrence, known.len())
    }
    fn journaled(&mut self, journal: Value, path: Option<&str>, by: &str) -> Result<Value> {
        activity::record_journal(&self.env, &journal, path, by);
        Ok(json!({"journal":journal}))
    }
    pub fn apps(&self) -> Value {
        let c = config::load(&self.env);
        let mut out = json!({});
        for (key, _, fallback) in APPS {
            out[key] = json!(
                self.env
                    .app_overrides
                    .get(key)
                    .cloned()
                    .unwrap_or_else(|| c["apps"][key].as_str().unwrap_or(fallback).into())
            );
        }
        out
    }
    /// The saved choices of config.json the window shows, with where the file is and which OS this is.
    fn prefs(&self) -> Value {
        let c = config::load(&self.env);
        json!({
            "theme":c["theme"],"design":c["design"],"updates":c["updates"],
            "configured":c["roots"].is_array(),
            "configPath":paths::tilde(&self.env.config_dir.join("config.json"),&self.env.home)
        })
    }
    pub fn request(&mut self, name: &str, b: &Value) -> Result<Value> {
        self.request_as(name, b, "app")
    }
    pub fn request_as(&mut self, name: &str, b: &Value, by: &str) -> Result<Value> {
        let mut outcome = self.execute(name, b, by)?;
        if outcome.refresh.needed() {
            match outcome.refresh.read(&self.env, self.current.clone()) {
                Ok((snapshot, _)) => {
                    self.cache_snapshot(&snapshot);
                    self.current = Some(snapshot.clone());
                    if matches!(name, "setup/save" | "connector/add" | "connector/remove") {
                        return Ok(snapshot);
                    }
                    outcome.value["snapshot"] = snapshot;
                }
                Err(error) => {
                    // The disk transaction already succeeded; callers must not retry it as a failed action.
                    self.debug(&format!("{name} saved; refresh failed: {error}"));
                    let mut warnings = array(&outcome.value["warnings"]);
                    warnings.push(json!(format!("Changes saved, but the view could not refresh: {error}")));
                    outcome.value["warnings"] = json!(warnings);
                }
            }
        }
        Ok(outcome.value)
    }
    /// Executes the action without waiting for a scan. Desktop refreshes run outside its service lock.
    pub fn execute(&mut self, name: &str, b: &Value, by: &str) -> Result<RequestOutcome> {
        if runs_long_request(&self.env, name, b) {
            // An Undo needs no scan.
            let snap = if runs_long(name) { self.snapshot()? } else { json!({}) };
            let outcome = long_action(&self.env, &snap, name, b, by)?;
            if changes_history(name)
                && let Some(snapshot) = self.current.as_mut()
            {
                snapshot["proposals"] = json!([]);
            }
            return Ok(outcome);
        }
        let apply_kind = if name == "apply" {
            self.snapshot()?["proposals"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|p| p["id"] == b["id"])
                .map(|p| string(&p["action"], "type").to_owned())
        } else {
            None
        };
        let value = self.execute_action(name, b, by)?;
        let refresh = match name {
            "archive" | "restore" | "delete" | "move" | "undo" | "log/undo" | "setup/save" | "new" => Refresh::full(),
            "connector/add" | "connector/remove" => Refresh { watches: true, ..Refresh::agents() },
            "apply" if matches!(apply_kind.as_deref(), Some("archive" | "trash" | "clear")) => Refresh::full(),
            "apply" => Refresh { watches: true, ..Refresh::agents() },
            "backup/auto" | "backup/only" | "backup/restore" | "session/keep" => Refresh::agents(),
            "session/delete" | "storage/free" => Refresh { watches: true, ..Refresh::agents() },
            "proposal/dismiss" => Refresh::agents(),
            "clean" => Refresh::full(),
            "secrets/keep-out" => Refresh { projects: BTreeSet::from([string(b, "id").into()]), ..Refresh::default() },
            "report/close" => Refresh::reports(),
            _ => Refresh::default(),
        };
        if changes_history(name)
            && let Some(snapshot) = self.current.as_mut()
        {
            // Grouped proposals can share history files; none remain valid until history is linked again.
            snapshot["proposals"] = json!([]);
        }
        Ok(RequestOutcome { value, refresh })
    }
    fn execute_action(&mut self, name: &str, b: &Value, by: &str) -> Result<Value> {
        let id = string(b, "id");
        match name {
            "snapshot" => self.snapshot(),
            "status" => Ok(json!({"busy":false})),
            "rescan" => self.rescan(),
            "apps" => Ok(self.apps()),
            "meta" => {
                let (node, dir) = self.editable(id)?;
                let key = string(b, "key");
                let value = string(b, "value");
                ops::with_lock(&self.env, || {
                    let latest = readers::tasks(&dir);
                    let before = latest["meta"][key].as_str().unwrap_or_default();
                    sidecar::set_meta(&dir, key, value)?;
                    if before != value {
                        let name = string(&node, "name");
                        let (title, say) = if key == "quiet" {
                            let codes = |text: &str| -> BTreeSet<String> {
                                text.split(',').map(str::trim).filter(|c| !c.is_empty()).map(str::to_owned).collect()
                            };
                            let (was, now) = (codes(before), codes(value));
                            match (now.difference(&was).next(), was.difference(&now).next()) {
                                (Some(code), _) => (
                                    format!("Muted “{}” on {name}", issue_name(code)),
                                    json!({"form":"muted","name":name,"check":code}),
                                ),
                                (None, Some(code)) => (
                                    format!("Unmuted “{}” on {name}", issue_name(code)),
                                    json!({"form":"unmuted","name":name,"check":code}),
                                ),
                                _ => (
                                    format!("Changed muted checks of {name}"),
                                    json!({"form":"changedMuted","name":name}),
                                ),
                            }
                        } else {
                            let field = files::capitalize(key);
                            if value.is_empty() {
                                (
                                    format!("{field} of {name} cleared"),
                                    json!({"form":format!("cleared{field}"),"name":name}),
                                )
                            } else {
                                (
                                    format!("{field} of {name} set to {value}"),
                                    json!({"form":format!("set{field}"),"name":name,(key):value}),
                                )
                            }
                        };
                        activity::record(
                            &self.env,
                            json!({"by":by,"title":title,"say":say,"path":dir,"key":format!("meta:{}:{key}",dir.display()),"undo":{"type":"meta","key":key,"value":before}}),
                        );
                    }
                    Ok(())
                })?;
                self.refreshed(id)
            }
            "todo" => {
                let (node, dir) = self.editable(id)?;
                let text = string(b, "text");
                let file = string(b, "file");
                let op = string(b, "op");
                let task_path = dir.join(file);
                if op != "add" {
                    if file != ".laci.md" && !array(&node["taskFiles"]).iter().any(|f| f["file"] == file) {
                        return Err("Unknown task file".into());
                    }
                    let checked = paths::workspace_path(&task_path.to_string_lossy(), &self.env)?;
                    if !checked.starts_with(&dir) {
                        return Err("Task file must stay inside the project".into());
                    }
                }
                ops::with_lock(&self.env, || {
                    let name = string(&node, "name");
                    let (detail, undo, title, form) = match op {
                        "add" => {
                            let step = text.split_whitespace().collect::<Vec<_>>().join(" ");
                            let step: String = step.chars().take(300).collect();
                            if step.is_empty() {
                                return Err("Write something first".into());
                            }
                            let task = sidecar::add_next_checked(&dir, &step, false)?;
                            (
                                step.clone(),
                                json!({"type":"drop","file":sidecar::SIDECAR,"text":readers::strip_md(&step),"line":task.line,"occurrence":task.occurrence,"count":task.count}),
                                format!("Added a next step to {name}"),
                                "addedStep",
                            )
                        }
                        "toggle" => {
                            let done = b["done"].as_bool().unwrap_or(false);
                            let task = self.checkbox(&node, b, &task_path)?;
                            let before = task.done;
                            if before == done {
                                return Ok(());
                            }
                            sidecar::toggle_check(&task_path, task.line, text, done)?;
                            (
                                text.into(),
                                json!({"type":"check","file":file,"text":text,"line":task.line,"occurrence":task.occurrence,"count":task.count,"done":before}),
                                format!("{} a to-do in {name}", if done { "Ticked" } else { "Unticked" }),
                                if done { "ticked" } else { "unticked" },
                            )
                        }
                        "edit" => {
                            let to = string(b, "to").split_whitespace().collect::<Vec<_>>().join(" ");
                            if to.is_empty() {
                                return Err("Write something first".into());
                            }
                            if to.chars().count() > 300 {
                                return Err("Keep a to-do under 300 characters".into());
                            }
                            let task = self.checkbox(&node, b, &task_path)?;
                            let was = sidecar::edit_check(&task_path, task.line, text, &to)?;
                            let now = readers::strip_md(&to);
                            let after = sidecar::checkbox(&task_path, task.line, &now)?;
                            (
                                to.clone(),
                                json!({"type":"edit","file":file,"text":now,"was":was,"line":after.line,"occurrence":after.occurrence,"count":after.count}),
                                format!("Edited a to-do in {name}"),
                                "editedTodo",
                            )
                        }
                        "delete" => {
                            if file != ".laci.md" {
                                return Err("Only .laci.md tasks can be deleted here".into());
                            }
                            let task = self.checkbox(&node, b, &task_path)?;
                            let context = sidecar::delete_check_with_context(&task_path, task.line, text)?;
                            let restore =
                                json!({"raw":context.raw,"offset":context.offset,"afterHash":context.after_hash});
                            (
                                text.into(),
                                json!({"type":"add","file":file,"text":text,"line":task.line,"occurrence":task.occurrence,"count":task.count,"done":task.done,"restore":restore}),
                                format!("Deleted a next step from {name}"),
                                "deletedStep",
                            )
                        }
                        _ => return Err("Unknown to-do operation".into()),
                    };
                    activity::record(
                        &self.env,
                        json!({"by":by,"title":title,"say":{"form":form,"name":name},"detail":detail,"path":dir,"key":format!("todo:{}:{}:{}:{}",dir.display(),string(&undo,"file"),readers::strip_md(&detail),undo["occurrence"].as_u64().unwrap_or_default()),"undo":undo}),
                    );
                    Ok(())
                })?;
                self.refreshed(id)
            }
            "report/close" => {
                let snapshot = self.snapshot()?;
                let loose = b["item"].as_u64().map_or_else(|| string(b, "item").to_owned(), |n| n.to_string());
                reports::close_item(
                    &self.env,
                    &snapshot,
                    string(b, "report"),
                    b["text"].as_str().map_or(reports::ItemName::Loose(&loose), reports::ItemName::Exact),
                    if string(b, "state").is_empty() { "done" } else { string(b, "state") },
                    string(b, "note"),
                    by,
                )
            }
            "assistant/prompt" => {
                let snapshot = self.snapshot()?;
                match string(b, "kind") {
                    "review" => {
                        Ok(json!({"prompt":assistant::review(&self.env, &snapshot),"projectPath":self.env.home}))
                    }
                    "task" => {
                        let node = self.node(id)?;
                        let task = array(&node["tasks"])
                            .into_iter()
                            .find(|t| t["file"] == b["file"] && t["text"] == b["text"] && t["done"] == false)
                            .ok_or("That to-do is no longer open. Refresh and try again.")?;
                        Ok(
                            json!({"prompt":assistant::work_on(&self.env, &snapshot, &node, &task),"projectPath":node["path"]}),
                        )
                    }
                    "fix" => {
                        let node = self.node(id)?;
                        let prompt = assistant::fix(&self.env, &node, string(b, "code"))?;
                        Ok(json!({"prompt":prompt,"projectPath":node["path"]}))
                    }
                    _ => Err("Unknown prompt".into()),
                }
            }
            "notes" => {
                let (node, dir) = self.editable(id)?;
                let text: String = string(b, "text").chars().take(20_000).collect();
                let previous = self.notes_saved.get(id).cloned();
                let entry_id = ops::with_lock(&self.env, || {
                    let latest = readers::tasks(&dir);
                    let before = latest["notes"].as_str().unwrap_or_default();
                    let key = format!("notes:{}", dir.display());
                    let latest_entry = activity::read_log(&self.env, 300).into_iter().find(|e| e["key"] == key);
                    let sitting = by != "app"
                        || previous.as_ref().is_none_or(|(time, entry)| {
                            time.elapsed() > Duration::from_secs(600)
                                || latest_entry.as_ref().is_none_or(|e| e["id"] != *entry || e["canUndo"] != true)
                        });
                    sidecar::set_notes(&dir, &text)?;
                    if sitting && before != text {
                        let entry = activity::record(
                            &self.env,
                            json!({"by":by,"title":format!("Edited the notes of {}",string(&node,"name")),"say":{"form":"editedNotes","name":node["name"]},"path":dir,"key":key,"undo":{"type":"notes","text":before}}),
                        );
                        return Ok(Some(string(&entry, "id").to_owned()));
                    }
                    Ok(previous.as_ref().map(|(_, id)| id.clone()))
                })?;
                if let Some(entry) = entry_id {
                    self.notes_saved.insert(id.into(), (Instant::now(), entry));
                }
                self.refreshed(id)
            }
            "archive/plan" => {
                let snap = self.snapshot()?;
                scan::archive_plan(&self.env, &snap, id, b["destination"].as_str())
            }
            "restore/plan" => {
                let snap = self.snapshot()?;
                scan::restore_plan(&self.env, &snap, id, b["destination"].as_str())
            }
            "delete/plan" => {
                let node = self.node(id)?;
                crate::deletion::plan(&self.env, &node)
            }
            "secrets/check" => {
                let node = self.node(id)?;
                crate::secrets::check(&self.env, &node)
            }
            "secrets/keep-out" => {
                let node = self.node(id)?;
                crate::secrets::keep_out(&self.env, &node, &b["files"], by)
            }
            "delete" => {
                if b["confirm"] != true {
                    return Err("Review the removal plan and confirm before moving to Trash".into());
                }
                let node = self.node(id)?;
                crate::deletion::trash(&self.env, &node)?;
                activity::record(
                    &self.env,
                    json!({"by":by,"title":format!("Moved {} to {}",string(&node,"name"),platform::BIN.bare),"say":{"form":"trashed","name":node["name"]},"path":node["path"],"detail":"Restore through your file manager. External agent history was preserved."}),
                );
                Ok(json!({}))
            }
            "archive" => {
                let snap = self.snapshot()?;
                let j = ops::archive_project_to(
                    &self.env,
                    &snap,
                    id,
                    b["destination"].as_str(),
                    b["trashHeavy"].as_bool().unwrap_or(false),
                )?;
                self.journaled(j, Some(id), by)
            }
            "restore" => {
                let snap = self.snapshot()?;
                let j = ops::restore_project(&self.env, &snap, id, b["destination"].as_str())?;
                self.journaled(j, Some(id), by)
            }
            "move" => {
                let snap = self.snapshot()?;
                let j = ops::move_project(&self.env, &snap, id, string(b, "destination"), b)?;
                self.journaled(j, Some(id), by)
            }
            "apply" => {
                let snap = self.snapshot()?;
                let p =
                    array(&snap["proposals"]).into_iter().find(|p| p["id"] == id).ok_or("That suggestion is gone")?;
                if p["action"].is_null() {
                    return Err("Nothing to apply here; open the folders and decide".into());
                }
                let j = ops::apply_proposal(&self.env, &snap, &p, b["recovery"].as_str().unwrap_or("quarantine"))?;
                self.journaled(j, p["nodeId"].as_str(), by)
            }
            "proposal/dismiss" => {
                let back = b["undo"] == true;
                // Asked twice, as by a double click, the second finds it done already and changes nothing.
                let hidden = config::load(&self.env)["dismissed"][id].as_str().is_some_and(|at| files::age(at) < 90.0);
                if hidden != back {
                    return Ok(json!({"ok":true}));
                }
                let snap = self.snapshot()?;
                let title = if back {
                    array(&snap["dismissed"])
                        .into_iter()
                        .find(|p| p["id"] == id)
                        .map(|p| string(&p, "title").to_owned())
                } else {
                    array(&snap["proposals"])
                        .into_iter()
                        .find(|p| p["id"] == id)
                        .map(|p| string(&p, "title").to_owned())
                }
                .ok_or("That suggestion is gone")?;
                ops::with_lock(&self.env, || {
                    let mut c = config::load(&self.env);
                    if !c["dismissed"].is_object() {
                        c["dismissed"] = json!({});
                    }
                    let list = c["dismissed"].as_object_mut().expect("dismissed map");
                    // Expired entries go with every change, so the list stays short.
                    list.retain(|_, at| at.as_str().is_some_and(|at| files::age(at) < 90.0));
                    if back {
                        list.remove(id);
                    } else {
                        list.insert(id.to_owned(), json!(files::now()));
                    }
                    config::save(&self.env, &c)
                })?;
                activity::record(
                    &self.env,
                    json!({"by":by,"title":if back {format!("Suggested again: {title}")} else {format!("Dismissed: {title}")},
                        "say":{"form":if back {"suggestedAgain"} else {"dismissed"},"title":title}}),
                );
                Ok(json!({"ok":true}))
            }
            "clean" => {
                let snap = self.snapshot()?;
                let node = self.node(id)?;
                let parts: Vec<Value> = array(&node["size"]["parts"])
                    .iter()
                    .map(|p| json!(std::path::Path::new(string(&node, "path")).join(string(p, "path"))))
                    .collect();
                if parts.is_empty() {
                    return Err("Nothing to clean in this project".into());
                }
                let title = format!("Deleted the build output of {}", string(&node, "name"));
                let say = json!({"form":"clearedBuild","name":node["name"]});
                let j =
                    ops::apply_action_saying(&self.env, &snap, &title, say, &json!({"type":"clear","paths":parts}))?;
                self.journaled(j, node["path"].as_str(), by)
            }
            "undo" => undo_journal(&self.env, id, by),
            "log" => Ok(
                json!({"entries":activity::read_log(&self.env,300),"file":paths::tilde(&self.env.data_dir.join("laci.log"),&self.env.home)}),
            ),
            "log/undo" => undo_logged(&self.env, id, by),
            "log/open" => {
                platform::open(&self.env.data_dir.join("laci.log").to_string_lossy(), &self.env.home)?;
                Ok(json!({"ok":true}))
            }
            "backup/restore" => {
                let snap = self.snapshot()?;
                let result = ops::restore_backup(&self.env, &snap, string(b, "id"))?;
                let known = array(&snap["connectors"])
                    .into_iter()
                    .find(|c| c["provider"] == result["provider"])
                    .map(|c| string(&c, "name").to_owned());
                let mut say = json!({"form":"restoredChat"});
                if let Some(ai) = &known {
                    say["ai"] = json!(ai);
                }
                let name = known.unwrap_or_else(|| "agent".into());
                activity::record(
                    &self.env,
                    json!({"by":by,"title":format!("Restored a {name} session from the backup"),"say":say,"path":result["restored"],"detail":result["title"]}),
                );
                Ok(result)
            }
            "session/delete" => {
                let snap = self.snapshot()?;
                let files: Vec<String> = b["files"]
                    .as_array()
                    .ok_or("Choose the sessions to delete")?
                    .iter()
                    .map(|f| f.as_str().map(str::to_owned).ok_or("Invalid session"))
                    .collect::<std::result::Result<_, _>>()?;
                let journal = ops::delete_sessions(&self.env, &snap, &files)?;
                self.journaled(journal, None, by)
            }
            "session/keep" => {
                let on = b["keep"].as_bool().ok_or("Choose keep or not")?;
                let sessions = b["sessions"].as_array().ok_or("Choose the sessions")?;
                let changed = ops::with_lock(&self.env, || agents::keep(&self.env, sessions, on))?;
                Ok(json!({"changed":changed}))
            }
            "storage" => storage::report(&self.env),
            "storage/free" => {
                let result = storage::free(&self.env, string(b, "part"))?;
                activity::record(
                    &self.env,
                    json!({"by":by,"title":result["title"],"say":result["say"],"detail":format!("{} freed",scan::bytes(result["freed"].as_u64().unwrap_or_default()))}),
                );
                Ok(result)
            }
            // Which projects the copy of AI chats takes: `only` is null for every one, or the chosen folders and
            // whether chats outside every project are copied (`copy_choice`). It changes nothing the copy holds.
            "backup/only" => {
                let only = crate::copy_choice::setting(&self.env, &b["only"])?;
                // The projects among the chosen folders, by the scan the window shows: what the Log tells.
                let projects = match &self.current {
                    Some(snapshot) => crate::copy_choice::projects(&self.env, &only, &snapshot["nodes"]),
                    None => 0,
                };
                ops::with_lock(&self.env, || {
                    let mut c = config::load(&self.env);
                    let before = c.get("backupOnly").cloned().unwrap_or(Value::Null);
                    if before == only {
                        return Ok(());
                    }
                    if only.is_null() {
                        c.as_object_mut().ok_or("Invalid config")?.remove("backupOnly");
                    } else {
                        c["backupOnly"] = only.clone();
                    }
                    config::save(&self.env, &c)?;
                    activity::record(&self.env, chosen_entry(&only, &before, projects, by));
                    Ok(())
                })?;
                Ok(json!({"only":only}))
            }
            "backup/auto" => {
                let on = b["on"].as_bool().ok_or("Choose on or off")?;
                ops::with_lock(&self.env, || {
                    let mut c = config::load(&self.env);
                    if c["autoBackup"].as_bool().unwrap_or(false) != on {
                        c["autoBackup"] = json!(on);
                        config::save(&self.env, &c)?;
                        activity::record(
                            &self.env,
                            json!({"by":by,"title":format!("Automatic history backup turned {}",if on {"on"} else {"off"}),
                                "say":{"form":if on {"autoBackupOn"} else {"autoBackupOff"}}}),
                        );
                    }
                    Ok(())
                })?;
                Ok(json!({"on":on}))
            }
            "theme" => {
                let theme = string(b, "theme");
                if !["", "light", "dark"].contains(&theme) {
                    return Err("Unknown theme".into());
                }
                ops::with_lock(&self.env, || {
                    let mut c = config::load(&self.env);
                    if theme.is_empty() {
                        c.as_object_mut().ok_or("Invalid config")?.remove("theme");
                    } else {
                        c["theme"] = json!(theme);
                    }
                    config::save(&self.env, &c)
                })?;
                Ok(json!({"theme":theme}))
            }
            "design" => {
                let design = string(b, "design");
                if !["simple", "detailed"].contains(&design) {
                    return Err("Unknown design".into());
                }
                ops::with_lock(&self.env, || {
                    let mut c = config::load(&self.env);
                    c["design"] = json!(design);
                    config::save(&self.env, &c)
                })?;
                Ok(json!({"design":design}))
            }
            // Whether Laci looks for a new version by itself once a day. It answers with the saved choices, as
            // `prefs` does, so the window can show them at once.
            "updates" => {
                let updates = string(b, "updates");
                if !["daily", "off"].contains(&updates) {
                    return Err("Unknown update choice".into());
                }
                ops::with_lock(&self.env, || {
                    let mut c = config::load(&self.env);
                    c["updates"] = json!(updates);
                    config::save(&self.env, &c)
                })?;
                Ok(self.prefs())
            }
            // The saved choices the window shows. Its start-up script is fixed when the window opens, so the page
            // asks here after a reload.
            "prefs" => Ok(self.prefs()),
            "setup/info" => self.setup_info(),
            "setup/discover" => self.discover_roots(),
            "setup/save" => {
                let roots = config::validate_roots(&self.env, &b["roots"])?;
                if b.get("terminalTarget").is_some()
                    && !matches!(b["terminalTarget"].as_str(), Some("internal" | "external"))
                {
                    return Err("Unknown terminal target".into());
                }
                let apps = config::validate_apps(&b["apps"])?;
                let archive_dir =
                    b.get("archiveDir").map(|v| config::validate_archive_dir(&self.env, v)).transpose()?;
                let reports_dir =
                    b.get("reportsDir").map(|v| config::validate_reports_dir(&self.env, v)).transpose()?;
                let presets = array(&b["presets"]);
                let catalog = agents::catalog(&self.env);
                let existing = config::load(&self.env);
                if presets
                    .iter()
                    .any(|p| !catalog.iter().any(|c| &c["id"] == p) && !array(&existing["presets"]).contains(p))
                {
                    return Err("Unknown connector".into());
                }
                ops::with_lock(&self.env, || {
                    let mut c = config::load(&self.env);
                    let before = json!({"type":"config","roots":c["roots"],"presets":c["presets"],"apps":c["apps"],"archiveDir":c["archiveDir"],"reportsDir":c["reportsDir"],"rootIdentities":c["rootIdentities"],"terminalTarget":c["terminalTarget"]});
                    c["roots"] = roots;
                    if let Some(target) = b.get("terminalTarget") {
                        c["terminalTarget"] = target.clone();
                    }
                    c["presets"] = json!(presets);
                    let mut apps = apps;
                    for (key, _, _) in APPS {
                        if self.env.app_overrides.get(key).is_some_and(|o| apps[key].as_str() == Some(o)) {
                            match c["apps"].get(key) {
                                Some(kept) => apps[key] = kept.clone(),
                                None => drop(apps.as_object_mut().and_then(|a| a.remove(key))),
                            }
                        }
                    }
                    c["apps"] = apps;
                    if let Some(archive_dir) = archive_dir {
                        c["archiveDir"] = archive_dir;
                    }
                    // The reports folder is only read: it is not a scan root and grants no project actions.
                    if let Some(reports_dir) = reports_dir {
                        c["reportsDir"] = reports_dir;
                    }
                    // The folder of the copy of AI chats keeps the identity it was recorded with when it was chosen.
                    c["rootIdentities"] =
                        config::root_identities(&self.env, &config::known_locations(&c), &c["rootIdentities"]);
                    config::save(&self.env, &c)?;
                    let detail = settings_detail(&self.env, &before, &c);
                    if !detail.is_empty() {
                        activity::record(
                            &self.env,
                            json!({"by":by,"title":"Changed settings","say":{"form":"changedSettings"},"detail":detail,"key":"settings","undo":before}),
                        );
                    }
                    Ok(())
                })?;
                Ok(json!({}))
            }
            "new/info" => Ok(
                json!({"templates":create::templates(&self.env),"templatesDir":paths::tilde(&self.env.config_dir.join("templates"),&self.env.home),"hosts":create::hosts(),"recipes":create::generator::recipes(&self.env)}),
            ),
            "new/template" => create::add_template(&self.env, string(b, "path")),
            "new/recipe" => create::generator::save(&self.env, &b["recipe"]),
            "new/preview" => Ok(create::generator::plan(&self.env, b)?.preview()),
            "new" => {
                let r = create::create_project(&self.env, b)?;
                activity::record(
                    &self.env,
                    json!({"by":by,"title":format!("Created {}",string(b,"name")),"say":{"form":"created","name":string(b,"name")},"path":r["path"],"detail":r["warnings"]}),
                );
                Ok(r)
            }
            "connector/add" | "connector/remove" => {
                let snap = self.snapshot()?;
                ops::with_lock(&self.env, || {
                    let mut c = config::load(&self.env);
                    if !c["presets"].is_array() {
                        c["presets"] = json!(
                            array(&snap["connectors"])
                                .iter()
                                .filter(|x| x["builtin"] == true)
                                .map(|x| x["id"].clone())
                                .collect::<Vec<_>>()
                        );
                    }
                    let (key, title, say, undo) = if name == "connector/remove" {
                        let old = array(&snap["connectors"])
                            .into_iter()
                            .find(|c| c["id"] == id)
                            .ok_or("Unknown connector")?;
                        let custom = array(&c["custom"]).into_iter().find(|s| s["id"] == id);
                        c["presets"] = json!(array(&c["presets"]).into_iter().filter(|p| p != id).collect::<Vec<_>>());
                        c["custom"] =
                            json!(array(&c["custom"]).into_iter().filter(|p| p["id"] != id).collect::<Vec<_>>());
                        // A tool Laci only starts has no history to speak of.
                        let tool = old["link"]["kind"] == "none";
                        (
                            id.to_owned(),
                            format!("Removed {}{}", string(&old, "name"), if tool { "" } else { " history" }),
                            json!({"form":if tool {"removedTool"} else {"removedHistory"},"ai":old["name"]}),
                            if let Some(spec) = custom {
                                json!({"type":"connector","spec":spec})
                            } else {
                                json!({"type":"connector","preset":id})
                            },
                        )
                    } else if let Some(preset) = b["preset"].as_str() {
                        let old = agents::catalog(&self.env)
                            .into_iter()
                            .find(|c| c["id"] == preset)
                            .ok_or("Unknown connector")?;
                        let mut presets = array(&c["presets"]);
                        if !presets.contains(&json!(preset)) {
                            presets.push(json!(preset));
                        }
                        c["presets"] = json!(presets);
                        (
                            preset.into(),
                            format!("Added {} history", string(&old, "name")),
                            json!({"form":"addedHistory","ai":old["name"]}),
                            json!({"type":"connector","remove":preset}),
                        )
                    } else {
                        let mut spec = config::validate_connector(&self.env, b)?;
                        let base = string(&spec, "id").to_owned();
                        let mut n = 2;
                        while array(&c["custom"]).iter().any(|s| s["id"] == spec["id"]) {
                            spec["id"] = json!(format!("{base}-{n}"));
                            n += 1;
                        }
                        let key = string(&spec, "id").to_owned();
                        let mut custom = array(&c["custom"]);
                        custom.push(spec.clone());
                        c["custom"] = json!(custom);
                        let tool = spec["link"]["kind"] == "none";
                        (
                            key.clone(),
                            format!("Added {}{}", string(&spec, "name"), if tool { "" } else { " history" }),
                            json!({"form":if tool {"addedTool"} else {"addedHistory"},"ai":spec["name"]}),
                            json!({"type":"connector","remove":key}),
                        )
                    };
                    config::save(&self.env, &c)?;
                    activity::record(
                        &self.env,
                        json!({"by":by,"title":title,"say":say,"key":format!("connector:{key}"),"undo":undo}),
                    );
                    Ok(())
                })?;
                Ok(json!({}))
            }
            "agent/mcp" => Ok(json!({"agents":crate::mcp_setup::statuses(&self.env)})),
            "agent/mcp/apply" => crate::mcp_setup::change(&self.env, string(b, "provider"), b["remove"] == true, by),
            "health" => {
                let node = self.node(string(b, "id"))?;
                Ok(readers::health(&paths::workspace_path(string(&node, "path"), &self.env)?))
            }
            "ls" => {
                let raw = b["path"].as_str().unwrap_or(self.env.home.to_str().unwrap_or_default());
                let path = paths::workspace_path(raw, &self.env)?;
                if !path.is_dir() {
                    return Err("That folder doesn't exist anymore".into());
                }
                // Each entry's own metadata comes with the listing. Only a link can lead out of the folder, which is
                // checked already, and only a link's target is read.
                let entries: Vec<_> = files::entries(&path)
                    .into_iter()
                    .take(5000)
                    .map(|e| {
                        let (path, meta) = (e.path(), e.metadata().ok());
                        let link = meta.as_ref().is_some_and(|m| m.is_symlink());
                        let (dir, at) = if link {
                            let allowed = paths::workspace_path(&path.to_string_lossy(), &self.env).is_ok();
                            (allowed && path.is_dir(), files::modified(&path))
                        } else {
                            let dir = meta.as_ref().is_some_and(|m| m.is_dir());
                            (dir, meta.as_ref().map(files::modified_at).unwrap_or_default())
                        };
                        let hidden = platform::hidden(&e.file_name());
                        json!({"name":e.file_name().to_string_lossy(),"path":path,"dir":dir,"link":link,"size":meta.map(|m|m.len()),"at":at,"git":dir&&path.join(".git").exists(),"hidden":hidden})
                    })
                    .collect();
                Ok(json!({"path":path,"entries":entries}))
            }
            "ls/newest" => {
                let path = paths::workspace_path(string(b, "path"), &self.env)?;
                let mut out = json!({});
                for e in files::entries(&path).into_iter().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).take(500)
                {
                    let newest = files::walk(&e.path(), false)
                        .filter(|e| e.file_type().is_file() && e.file_name() != ".laci.md")
                        .take(3000)
                        .map(|e| e.metadata().map(|meta| files::modified_at(&meta)).unwrap_or_default())
                        .max()
                        .unwrap_or_else(|| files::modified(&e.path()));
                    out[e.file_name().to_string_lossy().as_ref()] = json!(newest);
                }
                Ok(out)
            }
            "open/url" => {
                let url = string(b, "url");
                let url = if url.starts_with("https://") || url.starts_with("http://") {
                    url
                } else if url.starts_with("mailto:") {
                    // Only the address: a mail link can also ask the mail program to attach a file.
                    url.split('?').next().unwrap_or(url)
                } else {
                    return Err("Only web and mail addresses can be opened".into());
                };
                platform::open(url, &self.env.home)?;
                Ok(json!({"ok":true}))
            }
            "open" => self.open(b),
            "reports/read" | "reports/search" | "reports/open" => {
                let snapshot = self.snapshot()?;
                crate::reports::request(&self.env, &snapshot, &self.apps(), name, b)
            }
            _ => Err(format!("Unknown action: {name}")),
        }
    }
    pub fn setup_info(&mut self) -> Result<Value> {
        let c = config::load(&self.env);
        let roots: Vec<_> = array(&c["roots"])
            .iter()
            .filter_map(Value::as_str)
            .map(|s| json!(paths::expand(s, &self.env.home)))
            .collect();
        Ok(
            json!({"configured":c["roots"].is_array(),"roots":roots,"rootStatus":scan::root_status(&self.env,&c),"archiveDir":c["archiveDir"].as_str().filter(|s|!s.is_empty()).map(|s|paths::expand(s,&self.env.home).to_string_lossy().into_owned()).unwrap_or_default(),"reportsDir":c["reportsDir"].as_str().filter(|s|!s.is_empty()).map(|s|paths::expand(s,&self.env.home).to_string_lossy().into_owned()).unwrap_or_default(),"candidates":[],"presets":array(&c["presets"]),"custom":array(&c["custom"]).len(),"apps":self.apps(),"terminalTarget":c["terminalTarget"].as_str().unwrap_or("internal"),"installed":installed_apps(),"git":crate::git::runs()}),
        )
    }
    /// Optional shallow discovery. Opening Settings never walks Home or selects suggestions.
    fn discover_roots(&self) -> Result<Value> {
        let mut candidates = Vec::new();
        let mut inspected = 0usize;
        let started = Instant::now();
        for entry in fs::read_dir(&self.env.home)
            .map_err(|e| e.to_string())?
            .take(2000)
            .filter_map(std::result::Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) && !platform::hidden(&e.file_name()))
            .take(100)
        {
            let mut repos = 0usize;
            for entry in
                walkdir::WalkDir::new(entry.path()).max_depth(3).follow_links(false).into_iter().filter_entry(|e| {
                    e.depth() == 0
                        || (!platform::hidden(e.file_name())
                            && !files::HEAVY.contains(&e.file_name().to_string_lossy().as_ref()))
                })
            {
                if inspected >= 4000 || started.elapsed() > Duration::from_secs(2) {
                    break;
                }
                inspected += 1;
                if entry.is_ok_and(|e| e.file_type().is_dir() && e.path().join(".git").is_dir()) {
                    repos += 1;
                }
            }
            candidates.push(json!({"path":entry.path(),"repos":repos}));
            if inspected >= 4000 || started.elapsed() > Duration::from_secs(2) {
                break;
            }
        }
        candidates.sort_by_key(|c| std::cmp::Reverse(c["repos"].as_u64().unwrap_or_default()));
        Ok(json!({"candidates":candidates,"limited":inspected>=4000 || started.elapsed()>Duration::from_secs(2)}))
    }
    pub fn agent_context(&mut self, body: &Value) -> Result<(crate::launch::LaunchRequest, Option<Value>)> {
        let mut body = body.clone();
        if body.get("target").is_none() {
            body["target"] = config::load(&self.env)["terminalTarget"].clone();
        }
        let request = crate::launch::LaunchRequest::from_value(&body)?;
        let snapshot = self.snapshot()?;
        let connected = agents::connectors(&self.env, &config::load(&self.env));
        if !connected.iter().any(|c| c["provider"] == request.provider && c["capabilities"]["launch"] == true) {
            return Err("Add this agent connector before launching it".into());
        }
        let session = if let Some(id) = &request.session_id {
            Some(
                array(&snapshot["sessions"])
                    .into_iter()
                    .find(|s| {
                        s["provider"] == request.provider
                            && s["sessionId"] == *id
                            && connected.iter().any(|c| c["id"] == s["connector"])
                    })
                    .ok_or("That session is no longer available; refresh history")?,
            )
        } else {
            None
        };
        Ok((request, session))
    }
    pub fn action(&mut self, node: &Value, what: &str, arg: &str) -> Result<(Option<String>, bool, String)> {
        let title = string(node, "name").to_owned();
        match what {
            "shell" | "terminal" => Ok((None, false, title)),
            "resume" => {
                let snap = self.snapshot()?;
                let sessions: Vec<_> = array(&snap["sessions"])
                    .into_iter()
                    .filter(|s| s["sessionId"] == arg && s["cwd"] == node["path"])
                    .collect();
                if sessions.len() != 1 {
                    return Err("Unknown or ambiguous session".into());
                }
                let (request, session) = self.agent_context(
                    &json!({"provider":sessions[0]["provider"],"sessionId":arg,"projectPath":node["path"]}),
                )?;
                let command = crate::launch::resolve(&self.env, &request, session.as_ref())?;
                let argv = std::iter::once(&command.executable)
                    .chain(command.args.iter())
                    .map(|v| shell_quote(v))
                    .collect::<Vec<_>>()
                    .join(" ");
                Ok((Some(argv), true, command.title))
            }
            "script" => {
                if !array(&node["stack"]["scripts"]).iter().any(|s| s["name"] == arg) {
                    return Err("Unknown script".into());
                }
                // The name comes from the project's package file and starts at once. One that begins with a dash
                // would reach the package manager as an option rather than as the script's name.
                if arg.starts_with('-') {
                    return Err("This script's name begins with a dash; run it from a terminal".into());
                }
                let pm = node["stack"]["packageManager"]
                    .as_str()
                    .filter(|s| ["npm", "pnpm", "yarn", "bun"].contains(s))
                    .unwrap_or("npm");
                Ok((
                    Some(format!("{pm} {}{}", if pm == "npm" { "run " } else { "" }, shell_quote(arg))),
                    true,
                    format!("{title} · {arg}"),
                ))
            }
            "fix" => {
                if !array(&node["issues"]).iter().any(|i| i["code"] == arg) {
                    return Err("Nothing to fix".into());
                }
                // The names in these commands come from the project: its folder, its remote and its branch. Each is
                // placed where the program can only read it as a name: after `--`, after `--end-of-options`, or
                // as a full ref.
                let command = match arg {
                    "no-remote" => {
                        format!("gh repo create --private --source . --remote origin --push -- {}", shell_quote(&title))
                    }
                    "no-commits" => "git add -A && git commit -m 'chore: initial commit'".into(),
                    "dirty" => "git status --short".into(),
                    // Without an upstream, a plain push has nowhere to go; set one on the first remote.
                    "unpushed" if string(&node["git"], "upstream").is_empty() => {
                        let remote = node["git"]["remotes"][0]["name"].as_str().unwrap_or("origin");
                        let branch = string(&node["git"], "branch");
                        if branch.is_empty() {
                            return Err("Check out a branch before pushing".into());
                        }
                        format!(
                            "git push -u --end-of-options {} {}",
                            shell_quote(remote),
                            shell_quote(&format!("refs/heads/{branch}"))
                        )
                    }
                    "unpushed" => "git push".into(),
                    "stash" => "git stash show -p stash@{0}".into(),
                    "no-git" => "git init".into(),
                    "behind" => "git pull --ff-only".into(),
                    _ => return Err("Nothing to fix".into()),
                };
                Ok((Some(command), false, title))
            }
            "summary" => {
                let providers: BTreeSet<_> = agents::connectors(&self.env, &config::load(&self.env))
                    .iter()
                    .filter(|c| c["capabilities"]["launch"] == true)
                    .filter_map(|c| c["provider"].as_str().map(str::to_owned))
                    .collect();
                let provider = if arg.is_empty() && providers.len() == 1 {
                    providers.iter().next().unwrap().as_str()
                } else if providers.contains(arg) {
                    arg
                } else {
                    return Err("Choose a connected agent to write the summary".into());
                };
                let (request, session) = self.agent_context(&json!({
                    "provider":provider,"projectPath":node["path"],
                    "prompt":"Read this project's README, package files and recent commits. Save a two-sentence project summary under ## Summary in .laci.md. Change nothing else."
                }))?;
                let command = crate::launch::resolve(&self.env, &request, session.as_ref())?;
                let argv = std::iter::once(&command.executable)
                    .chain(command.args.iter())
                    .map(|v| shell_quote(v))
                    .collect::<Vec<_>>()
                    .join(" ");
                Ok((Some(argv), true, format!("{title} · summary")))
            }
            _ => Err("Unknown action".into()),
        }
    }
    fn open(&mut self, b: &Value) -> Result<Value> {
        let id = string(b, "id");
        let what = string(b, "what");
        let apps = self.apps();
        if what == "copy" {
            // The copy of AI chats can be kept outside home and the scan locations; only its own folder opens so.
            let dir = crate::backup::dir(&self.env)?;
            if !dir.is_dir() {
                return Err("Laci hasn't copied any chats yet. Back up first.".into());
            }
            detach(string(&apps, "files"), &[dir.to_string_lossy().into_owned()], &dir)?;
        } else if what == "default" {
            let path = paths::workspace_path(id, &self.env)?;
            if !path.exists() {
                return Err("That file is gone".into());
            }
            platform::open(&path.to_string_lossy(), path.parent().unwrap_or(&self.env.home))?;
        } else if what == "link" {
            let node = self.place(id)?;
            let project = paths::workspace_path(string(&node, "path"), &self.env)?;
            let shown = match link_target(&project, string(b, "arg"))? {
                LinkTarget::Open(file) => {
                    platform::open(&file.to_string_lossy(), file.parent().unwrap_or(&project))?;
                    false
                }
                LinkTarget::Show(folder) => {
                    detach(string(&apps, "files"), &[folder.to_string_lossy().into_owned()], &folder)?;
                    true
                }
            };
            return Ok(json!({"ok":true,"shown":shown}));
        } else {
            let node = self.place(id)?;
            let cwd = paths::workspace_path(string(&node, "path"), &self.env)?;
            if what == "editor" || what == "files" {
                detach(string(&apps, what), &[cwd.to_string_lossy().into_owned()], &cwd)?;
            } else {
                let (cmd, run, _) = self.action(&node, what, string(b, "arg"))?;
                external_terminal(string(&apps, "terminal"), &cwd, cmd.as_deref(), !run)?;
            }
        }
        Ok(json!({"ok":true}))
    }
}
/// Where a link in a project's README leads.
#[derive(Debug, PartialEq)]
pub enum LinkTarget {
    /// A document inside the project, for the system's default viewer.
    Open(PathBuf),
    /// A folder for the file manager: the target itself, or the one holding a file that is not a document.
    Show(PathBuf),
}
/// File types that only display. Whatever else a link names is shown in its folder, never started.
const DOCUMENTS: [&str; 19] = [
    "md", "markdown", "txt", "rst", "adoc", "pdf", "png", "jpg", "jpeg", "gif", "webp", "bmp", "csv", "tsv", "json",
    "yaml", "yml", "toml", "log",
];
fn percent_decoded(text: &str) -> Option<String> {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('%') {
        out.extend_from_slice(&rest.as_bytes()[..at]);
        out.push(u8::from_str_radix(rest.get(at + 1..at + 3)?, 16).ok()?);
        rest = &rest[at + 3..];
    }
    out.extend_from_slice(rest.as_bytes());
    String::from_utf8(out).ok()
}
/// A README is not trusted: its link text can promise one thing and name another. The target must be inside
/// the project, also after links on disk are followed.
pub fn link_target(project: &Path, href: &str) -> Result<LinkTarget> {
    let outside = "That link leads outside this project";
    let raw = href.split(['#', '?']).next().unwrap_or_default();
    let decoded = percent_decoded(raw).unwrap_or_else(|| raw.to_owned());
    // Like on code hosts, a leading slash means the top of the project.
    let relative = decoded.trim_start_matches('/');
    if relative.is_empty() || relative.contains('\0') {
        return Err("That link has no file to open".into());
    }
    let target = paths::normalize(&project.join(relative));
    if !target.starts_with(project) {
        return Err(outside.into());
    }
    let real = target.canonicalize().map_err(|_| "That file is gone".to_owned())?;
    if !real.starts_with(project.canonicalize().map_err(|_| "That folder is gone".to_owned())?) {
        return Err(outside.into());
    }
    let document =
        real.extension().and_then(|e| e.to_str()).is_some_and(|e| DOCUMENTS.contains(&e.to_ascii_lowercase().as_str()));
    Ok(if real.is_dir() {
        LinkTarget::Show(real)
    } else if document {
        LinkTarget::Open(real)
    } else {
        LinkTarget::Show(real.parent().unwrap_or(project).to_owned())
    })
}
pub fn installed_apps() -> Value {
    let path = crate::process::host_path();
    let mut result = json!({});
    for (kind, choices) in platform::KNOWN_APPS {
        result[kind] = json!(
            choices
                .iter()
                .copied()
                .filter(|bin| std::env::split_paths(&path).any(|p| p.join(bin).is_file()))
                .collect::<Vec<_>>()
        );
    }
    result
}
pub fn detach(program: &str, args: &[String], cwd: &Path) -> Result<()> {
    let mut child = crate::process::command(program)
        .args(args)
        .current_dir(cwd)
        .env_remove("ELECTRON_RUN_AS_NODE")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Couldn't open {program}: {e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}
fn external_terminal(app: &str, cwd: &Path, cmd: Option<&str>, confirm: bool) -> Result<()> {
    detach(app, &platform::terminal_script_args(app, cwd, cmd, confirm)?, cwd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_big_number_has_its_thousands_apart() {
        for (n, said) in [(0, "0"), (999, "999"), (1785, "1,785"), (12_345_678, "12,345,678")] {
            assert_eq!(grouped(n), said);
        }
    }

    #[test]
    fn design_saves_only_the_two_designs_and_leaves_no_log_entry() {
        let home = tempfile::tempdir().unwrap();
        let env = Env::for_home(home.path().to_owned());
        let mut service = Service::new(env.clone());
        assert!(mutates("design") && !changes_history("design") && !mutates("prefs"));
        for design in ["simple", "detailed"] {
            assert_eq!(service.request("design", &json!({"design":design})).unwrap(), json!({"design":design}));
            assert_eq!(config::load(&env)["design"], design);
        }
        let saved = fs::read(env.config_dir.join("config.json")).unwrap();
        for body in [json!({"design":"Simple"}), json!({"design":"classic"}), json!({"design":""}), json!({})] {
            assert_eq!(service.request("design", &body).unwrap_err(), "Unknown design");
        }
        assert_eq!(fs::read(env.config_dir.join("config.json")).unwrap(), saved);
        assert!(activity::read_log(&env, 100).is_empty());
    }

    #[test]
    fn updates_saves_the_choice_answers_like_prefs_and_leaves_no_log_entry() {
        let home = tempfile::tempdir().unwrap();
        let env = Env::for_home(home.path().to_owned());
        let mut service = Service::new(env.clone());
        assert!(mutates("updates") && !changes_history("updates"));
        config::save(&env, &json!({"roots":["~/project"],"theme":"dark","design":"simple"})).unwrap();
        for choice in ["daily", "off"] {
            let answer = service.request("updates", &json!({"updates":choice})).unwrap();
            assert_eq!(answer, service.request("prefs", &json!({})).unwrap());
            assert_eq!((answer["updates"].as_str(), answer["design"].as_str()), (Some(choice), Some("simple")));
            let saved = config::load(&env);
            assert_eq!((saved["updates"].as_str(), saved["roots"][0].as_str()), (Some(choice), Some("~/project")));
        }
        let saved = fs::read(env.config_dir.join("config.json")).unwrap();
        for body in [
            json!({"updates":"weekly"}),
            json!({"updates":"Daily"}),
            json!({"updates":""}),
            json!({"updates":true}),
            json!({}),
        ] {
            assert_eq!(service.request("updates", &body).unwrap_err(), "Unknown update choice", "{body}");
        }
        assert_eq!(fs::read(env.config_dir.join("config.json")).unwrap(), saved);
        assert!(activity::read_log(&env, 100).is_empty());
    }

    #[test]
    fn prefs_reads_the_saved_choices_without_writing() {
        let home = tempfile::tempdir().unwrap();
        let env = Env::for_home(home.path().to_owned());
        let mut service = Service::new(env.clone());
        let path = "~/.config/laci/config.json";
        assert_eq!(
            service.request("prefs", &json!({})).unwrap(),
            json!({"theme":null,"design":null,"updates":null,"configured":false,"configPath":path})
        );
        assert!(!env.config_dir.join("config.json").exists());
        config::save(&env, &json!({"roots":["~/project"],"theme":"dark","design":"detailed","updates":"off"})).unwrap();
        assert_eq!(
            service.request("prefs", &json!({})).unwrap(),
            json!({"theme":"dark","design":"detailed","updates":"off","configured":true,"configPath":path})
        );
        config::save(&env, &json!({"roots":[],"theme":"blue","design":"classic","updates":"weekly"})).unwrap();
        assert_eq!(
            service.request("prefs", &json!({})).unwrap(),
            json!({"theme":null,"design":null,"updates":null,"configured":true,"configPath":path})
        );
        assert!(activity::read_log(&env, 100).is_empty());
    }
}
