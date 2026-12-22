use super::*;
use hwatch_platform::atomic_write;
use serde_json::{Value, json};
use std::fs;

const PROFILE: &str = "agy-default";
const KEY: &str = "harness-watch";

struct Document {
    path: PathBuf,
    original: Option<Vec<u8>>,
    before: Value,
    data: Value,
}
impl Document {
    fn read(path: PathBuf) -> io::Result<Self> {
        let original = match fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let data: Value = match &original {
            Some(bytes) => {
                serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))?
            }
            None => json!({}),
        };
        if !data.is_object() {
            return Err(io::Error::other("expected a JSON object"));
        }
        Ok(Self {
            path,
            original,
            before: data.clone(),
            data,
        })
    }
    fn remove(&mut self, key: &str) {
        self.data.as_object_mut().unwrap().remove(key);
    }
}

pub struct InstallPlan(Vec<Document>);
impl InstallPlan {
    pub fn changes(&self) -> impl Iterator<Item = &Path> {
        self.0
            .iter()
            .filter(|d| d.before != d.data)
            .map(|d| d.path.as_path())
    }
    pub fn apply(self) -> io::Result<()> {
        let mut applied: Vec<Document> = Vec::new();
        for doc in self.0 {
            if let Err(error) = doc.write() {
                let mut failures = Vec::new();
                for previous in applied.iter().rev() {
                    if let Err(e) = previous.restore() {
                        failures.push(format!("{}: {e}", previous.path.display()));
                    }
                }
                if !failures.is_empty() {
                    return Err(io::Error::other(format!(
                        "{error}; rollback failed: {}",
                        failures.join(", ")
                    )));
                }
                return Err(error);
            }
            if doc.before != doc.data {
                applied.push(doc);
            }
        }
        Ok(())
    }
}

impl Document {
    fn write(&self) -> io::Result<()> {
        if Self::read(self.path.clone())?.original != self.original {
            return Err(io::Error::other("configuration changed; retry"));
        }
        if self.before != self.data {
            fs::create_dir_all(self.path.parent().unwrap())?;
            atomic_write(&self.path, &serde_json::to_vec_pretty(&self.data)?)?;
        }
        Ok(())
    }
    fn restore(&self) -> io::Result<()> {
        if fs::read(&self.path)? != serde_json::to_vec_pretty(&self.data)? {
            return Err(io::Error::other("configuration changed after write"));
        }
        match &self.original {
            Some(bytes) => atomic_write(&self.path, bytes),
            None => fs::remove_file(&self.path),
        }
    }
}

fn own(cmd: &str, bin: &Path) -> bool {
    let cmd = cmd.trim();
    if cmd.contains(['\n', '\r']) {
        return false;
    }
    let (exe, args) = if let Some(q @ ('"' | '\'')) = cmd.chars().next() {
        let Some((exe, tail)) = cmd[1..].split_once(q) else {
            return false;
        };
        if !tail.starts_with(char::is_whitespace) {
            return false;
        }
        (exe, tail)
    } else {
        let Some((exe, tail)) = cmd.split_once(char::is_whitespace) else {
            return false;
        };
        (exe, tail)
    };
    let executable = Path::new(exe);
    if executable != bin {
        if !executable.is_absolute() {
            return false;
        }
        let (Ok(actual), Ok(expected)) = (fs::canonicalize(executable), fs::canonicalize(bin))
        else {
            return false;
        };
        if actual != expected {
            return false;
        }
    }

    match args.split_whitespace().collect::<Vec<_>>().as_slice() {
        ["shim", "agy", "statusline"] => true,
        ["shim", "agy", "statusline", "--chain-profile", id] => {
            !id.starts_with('-')
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        }
        _ => false,
    }
}
pub fn chain_command(paths: &dyn PathsProvider, profile: &str) -> io::Result<Option<String>> {
    let chains = Document::read(paths.chains_config_path())?;
    let bin = paths
        .shared_bin_dir()
        .join(format!("hwatch{}", std::env::consts::EXE_SUFFIX));
    Ok(chains.data[profile]
        .as_str()
        .filter(|s| !own(s, &bin))
        .map(str::to_owned))
}

fn statusline(
    settings: &mut Document,
    chains: &mut Document,
    builder: &dyn HookCommandBuilder,
    bin: &Path,
    uninstall: bool,
    had_line: bool,
    recorded: Option<&str>,
) -> io::Result<()> {
    let line = &settings.data["statusLine"];
    if settings.data.get("statusLine").is_some() && !line.is_object() {
        return Err(io::Error::other("unsupported statusLine format"));
    }
    let current = line["command"].as_str();
    if line.get("command").is_some() && current.is_none() {
        return Err(io::Error::other("invalid statusLine command"));
    }
    if current.is_some_and(|s| Some(s) == recorded || own(s, bin)) {
        if uninstall {
            if let Some(previous) = chains.data[PROFILE].as_str().filter(|s| !own(s, bin)) {
                settings.data["statusLine"]["command"] = json!(previous);
                chains.remove(PROFILE);
            } else if current.unwrap().contains("--chain-profile") {
                return Err(io::Error::other("missing original statusLine command"));
            } else {
                let obj = settings.data["statusLine"].as_object_mut().unwrap();
                obj.remove("command");
                if obj.is_empty() && !had_line {
                    settings.remove("statusLine");
                }
            }
        }
        return Ok(());
    }
    if uninstall {
        return Ok(());
    }
    let cmd = if let Some(previous) = current {
        chains.data[PROFILE] = json!(previous);
        builder.build_chained_statusline_command(bin, "agy", PROFILE)
    } else {
        chains.remove(PROFILE);
        builder.build_command(bin, &["shim", "agy", "statusline"])
    }
    .map_err(io::Error::other)?;
    settings.data["statusLine"]["command"] = json!(cmd);
    Ok(())
}

pub(super) fn plan(
    paths: &dyn PathsProvider,
    builder: &dyn HookCommandBuilder,
    bin: &Path,
    opts: &InstallOptions,
) -> io::Result<InstallPlan> {
    let root = paths
        .harness_config_dir("agy")
        .ok_or_else(|| io::Error::other("missing agy directory"))?;
    let mut state = Document::read(paths.install_state_path())?;
    let mut settings = Document::read(root.join("antigravity-cli/settings.json"))?;
    let mut hooks = Document::read(root.join("config/hooks.json"))?;
    let mut chains = Document::read(paths.chains_config_path())?;
    let managed = state.data.get("agy").is_some();
    if managed && state.data["agy"]["root"] != json!(root) {
        return Err(io::Error::other(
            "different agy configuration already managed",
        ));
    }
    if opts.uninstall
        && !managed
        && hooks.data.get(KEY).is_none()
        && !settings.data["statusLine"]["command"]
            .as_str()
            .is_some_and(|s| own(s, bin))
    {
        return Ok(InstallPlan(vec![]));
    }
    let had_line = if managed {
        state.data["agy"]["had_line"] == true
    } else {
        !opts.uninstall && settings.data.get("statusLine").is_some()
    };
    statusline(
        &mut settings,
        &mut chains,
        builder,
        bin,
        opts.uninstall,
        had_line,
        state.data["agy"]["statusline_command"].as_str(),
    )?;
    if opts.uninstall {
        state.remove("agy");
        hooks.remove(KEY);
        return Ok(InstallPlan(vec![hooks, settings, state, chains]));
    }

    let mut group = json!({});
    for event in [
        "SessionStart",
        "PreInvocation",
        "PostToolUse",
        "PostInvocation",
        "Stop",
        "PreToolUse",
    ] {
        if event == "PreToolUse" && !opts.enable_pre_tool_use {
            continue;
        }
        let command = builder
            .build_command(bin, &["shim", "agy", "hook", event])
            .map_err(io::Error::other)?;
        let handlers = json!([{"type":"command","command":command}]);
        group[event] = if event.ends_with("ToolUse") {
            json!([{"matcher":"*","hooks":handlers}])
        } else {
            handlers
        };
    }
    hooks.data[KEY] = group;
    state.data["agy"] = json!({
        "root":root,
        "had_line":had_line,
        "statusline_command":settings.data["statusLine"]["command"]
    });
    Ok(InstallPlan(vec![chains, hooks, settings, state]))
}

pub fn repair_agy(
    paths: &dyn PathsProvider,
    builder: &dyn HookCommandBuilder,
    bin: &Path,
) -> io::Result<bool> {
    let mut state = Document::read(paths.install_state_path())?;
    let Some(root) = state.data["agy"]["root"].as_str() else {
        return Ok(false);
    };
    let mut settings = Document::read(Path::new(root).join("antigravity-cli/settings.json"))?;
    let Some(cmd) = settings.data["statusLine"]["command"].as_str() else {
        return Ok(false);
    };
    if state.data["agy"]["statusline_command"] == cmd || own(cmd, bin) || cmd.trim().is_empty() {
        return Ok(false);
    }
    let mut chains = Document::read(paths.chains_config_path())?;
    statusline(&mut settings, &mut chains, builder, bin, false, true, None)?;
    state.data["agy"]["statusline_command"] = settings.data["statusLine"]["command"].clone();
    InstallPlan(vec![chains, state, settings]).apply()?;
    Ok(true)
}
