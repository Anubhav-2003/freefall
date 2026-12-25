//! Finding, trusting and locking down the user's own Codex CLI
//! (`providers/chatgpt.py`), and signing in with it.
//!
//! Freefall never installs Codex and never opens its credential files: the CLI
//! signs in by itself, and only a category of its answer is kept.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use freefall_brain_api::ProviderError;
use freefall_pycompat::text::repr;
use serde_json::Value;
use tokio::process::Command;

use crate::config::Config;

pub const SIGN_IN_HINT: &str = "Run `freefall login` and choose Sign in with ChatGPT.";
pub const INSTALL_HINT: &str = "Freefall could not find a trusted Codex CLI. Install it yourself (see \
    developers.openai.com/codex), run `freefall login`, or set FREEFALL_CODEX_BIN to its absolute path.";
const NO_OWNERSHIP: &str = "Freefall could not find a trusted Codex CLI because file ownership checks are \
    unavailable on this platform. Choose another provider.";
const MCP_LIST_FAILED: &str = "could not list Codex MCP servers, so Freefall cannot turn them off";

/// Codex features turned off for the Freefall process, when this Codex version
/// has them (an unknown `--disable` name makes Codex refuse to start).
const DISABLE_FEATURES: &[&str] = &[
    "shell_tool",
    "unified_exec",
    "apps",
    "plugins",
    "browser_use",
    "browser_use_external",
    "computer_use",
    "in_app_browser",
    "image_generation",
    "view_image",
    "multi_agent",
    "multi_agent_v2",
    "memories",
    "hooks",
    "goals",
    "sleep_tool",
    "tool_suggest",
    "web_search_request",
    "web_search_cached",
    "standalone_web_search",
    "skill_mcp_dependency_install",
    "request_permissions_tool",
];
/// Fail closed: refuse to run a Codex that cannot turn this off.
const REQUIRED_DISABLED: &str = "shell_tool";

/// What Codex needs to run and reach the network; never an API key.
const ENV_KEEP: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "LANG",
    "TERM",
    "CODEX_HOME",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "https_proxy",
    "http_proxy",
    "no_proxy",
    "all_proxy",
    "__CF_USER_TEXT_ENCODING",
];
const SYSTEM_PATH: &[&str] = &["/usr/bin", "/bin", "/usr/sbin", "/sbin"];

/// The user's Codex CLI: one trusted path, and the environment and home
/// folder every command of it runs with.
#[derive(Clone, Debug)]
pub struct Codex {
    pub path: PathBuf,
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) home: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignIn {
    ChatGpt,
    ApiKey,
    SignedOut,
    Unknown,
}

/// Owned by root or this user, and not writable by others (or by a group
/// other than wheel and, on macOS, admin, whose members can act as root).
#[cfg(unix)]
fn safe_owner(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(m) = std::fs::metadata(path) else { return false };
    // SAFETY: getuid has no preconditions and cannot fail.
    let me = unsafe { libc::getuid() };
    if (m.uid() != 0 && m.uid() != me) || m.mode() & 0o002 != 0 {
        return false;
    }
    m.mode() & 0o020 == 0 || m.gid() == 0 || (cfg!(target_os = "macos") && m.gid() == 80)
}

#[cfg(not(unix))]
fn safe_owner(_: &Path) -> bool {
    false
}

#[cfg(unix)]
fn executable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c` is a NUL-terminated string that outlives the call.
    path.is_file() && unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0
}

#[cfg(not(unix))]
fn executable(_: &Path) -> bool {
    false
}

/// `path` itself when it is an executable file nobody but root, admins or
/// this user can replace: the file, its folder, and the file and folder a
/// symlink points to.
pub fn trusted_executable(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let real = path.canonicalize().ok()?;
    let safe = executable(&real) && safe_owner(&real) && safe_owner(real.parent()?) && safe_owner(path.parent()?);
    safe.then(|| path.to_path_buf())
}

/// Where `codex` usually lives; searched before PATH, so an earlier PATH
/// folder cannot shadow a normal install.
fn usual_dirs(home: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![
        home.join(".local/bin"),
        "/opt/homebrew/bin".into(),
        "/usr/local/bin".into(),
        home.join(".npm-global/bin"),
        home.join(".bun/bin"),
        home.join(".volta/bin"),
        home.join(".cargo/bin"),
    ];
    let mut nvm: Vec<PathBuf> = std::fs::read_dir(home.join(".nvm/versions/node"))
        .map(|d| d.filter_map(|e| Some(e.ok()?.path().join("bin"))).collect())
        .unwrap_or_default();
    nvm.sort();
    dirs.extend(nvm.into_iter().rev());
    dirs
}

/// PATH folders that may be searched: absolute, and not the current folder.
fn path_dirs(env: &BTreeMap<String, String>) -> Vec<PathBuf> {
    let cwd = std::env::current_dir().and_then(|d| d.canonicalize()).ok();
    std::env::split_paths(env.get("PATH").map_or("", String::as_str))
        .filter(|p| p.is_absolute() && (cwd.is_none() || p.canonicalize().ok() != cwd))
        .collect()
}

fn child_env(path: &Path, env: &BTreeMap<String, String>, home: &Path) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = env
        .iter()
        .filter(|(k, _)| ENV_KEEP.contains(&k.as_str()) || k.starts_with("LC_"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    // Only trusted folders: where codex was found, where it really lives (an
    // npm install runs `#!/usr/bin/env node`), the usual and the system ones.
    let mut dirs: Vec<PathBuf> = path.parent().map(Path::to_path_buf).into_iter().collect();
    dirs.extend(path.canonicalize().ok().and_then(|p| Some(p.parent()?.to_path_buf())));
    dirs.extend(usual_dirs(home));
    dirs.extend(SYSTEM_PATH.iter().map(PathBuf::from));
    let mut kept: Vec<PathBuf> = vec![];
    for d in dirs {
        if !kept.contains(&d) && d.is_dir() && safe_owner(&d) {
            kept.push(d);
        }
    }
    let joined = std::env::join_paths(kept).unwrap_or_default();
    out.insert("PATH".into(), joined.to_string_lossy().into_owned());
    out
}

/// A program such as `npx` in the usual and PATH folders, under the same
/// trust rule as `codex`, and the PATH to run it with. An app opened from
/// Finder has only the system folders on its own PATH.
pub fn find_tool(name: &str, env: &BTreeMap<String, String>) -> Option<(PathBuf, String)> {
    let home = PathBuf::from(env.get("HOME")?);
    let found = usual_dirs(&home)
        .into_iter()
        .chain(path_dirs(env))
        .filter(|d| safe_owner(d))
        .find_map(|d| trusted_executable(&d.join(name)))?;
    let path = child_env(&found, env, &home).remove("PATH")?;
    Some((found, path))
}

/// The user's Codex CLI, or why there is none. An explicit `codex_bin` is the
/// only path tried when it is set.
pub fn find_codex(cfg: &Config) -> Result<Codex, String> {
    if !cfg!(unix) {
        return Err(NO_OWNERSHIP.into());
    }
    let home = cfg
        .env
        .get("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
        .ok_or("Freefall could not look for the Codex CLI: HOME is not set")?;
    let explicit = cfg.codex_bin.trim();
    let found = if explicit.is_empty() {
        usual_dirs(&home)
            .into_iter()
            .chain(path_dirs(&cfg.env))
            .filter(|d| safe_owner(d))
            .find_map(|d| trusted_executable(&d.join("codex")))
    } else {
        let path = match explicit.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => explicit.into(),
        };
        trusted_executable(&path)
    };
    let path = found.ok_or(INSTALL_HINT)?;
    let env = child_env(&path, &cfg.env, &home);
    Ok(Codex { path, env, home })
}

impl Codex {
    fn command(&self, args: &[String]) -> Command {
        let mut c = Command::new(&self.path);
        // The home folder: no project config from wherever Freefall started.
        c.args(args).env_clear().envs(&self.env).current_dir(&self.home);
        c.kill_on_drop(true);
        c
    }

    /// (it succeeded, stdout, stderr), or None when it could not run.
    async fn run(&self, args: &[String]) -> Option<(bool, String, String)> {
        let out = self.command(args).stdin(Stdio::null()).output();
        let out = tokio::time::timeout(Duration::from_secs(15), out).await.ok()?.ok()?;
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        Some((out.status.success(), text(&out.stdout), text(&out.stderr)))
    }

    /// `codex login status`, as a category; its words are dropped.
    pub async fn sign_in_state(&self) -> SignIn {
        let Some((ok, out, err)) = self.run(&strings(&["login", "status"])).await else {
            return SignIn::Unknown;
        };
        let text = format!("{out}\n{err}").to_lowercase();
        if !ok || text.contains("not logged in") {
            SignIn::SignedOut
        } else if text.contains("chatgpt") {
            SignIn::ChatGpt
        } else if text.contains("api key") {
            SignIn::ApiKey
        } else {
            SignIn::Unknown
        }
    }

    /// `codex login`: Codex opens the browser and keeps the sign-in itself.
    pub async fn sign_in(&self) -> Result<(), String> {
        let status = self.command(&strings(&["login"])).status().await;
        match status {
            Ok(s) if s.success() => Ok(()),
            Ok(_) => Err("the ChatGPT sign-in did not finish".into()),
            Err(e) => Err(format!("could not start the Codex CLI ({e})")),
        }
    }

    /// The feature names of this Codex, asked once per installed version.
    async fn features(&self) -> Vec<String> {
        type Version = (PathBuf, Option<SystemTime>, u64);
        static SEEN: LazyLock<Mutex<HashMap<Version, Vec<String>>>> = LazyLock::new(Mutex::default);
        let version = std::fs::metadata(&self.path)
            .map(|m| (self.path.clone(), m.modified().ok(), m.len()))
            .ok();
        let seen = |v: &Version| SEEN.lock().ok()?.get(v).cloned();
        if let Some(known) = version.as_ref().and_then(seen) {
            return known;
        }
        let Some((true, out, _)) = self.run(&strings(&["features", "list"])).await else {
            return vec![];
        };
        let names: Vec<String> = out
            .lines()
            .filter_map(|l| l.split_whitespace().next().map(str::to_string))
            .collect();
        if let (Some(v), Ok(mut seen)) = (version, SEEN.lock()) {
            seen.insert(v, names.clone());
        }
        names
    }

    /// The names of every MCP server in the user's Codex config, or None when
    /// the list cannot be read completely. `flags` are the `--disable` flags:
    /// with plugins off, plugin servers are gone, and an override for a server
    /// Codex does not have makes it refuse to start.
    async fn mcp_servers(&self, flags: &[String]) -> Option<Vec<String>> {
        let mut args = flags.to_vec();
        args.extend(strings(&["mcp", "list", "--json"]));
        let (true, out, _) = self.run(&args).await? else {
            return None;
        };
        let list: Value = serde_json::from_str(&out).ok()?;
        // An entry without a name is a server that cannot be turned off.
        list.as_array()?
            .iter()
            .map(|s| s["name"].as_str().filter(|n| !n.is_empty()).map(str::to_string))
            .collect()
    }

    /// The arguments of the locked-down `codex app-server`, and the MCP
    /// servers they turn off. Fails when this Codex cannot be locked down.
    pub(crate) async fn launch_args(&self) -> Result<(Vec<String>, Vec<String>), ProviderError> {
        let features = self.features().await;
        let has = |f: &str| features.iter().any(|x| x == f);
        if !has(REQUIRED_DISABLED) {
            return Err(ProviderError::new(format!(
                "this Codex CLI cannot turn off {REQUIRED_DISABLED}, so Freefall will not run it. Update Codex \
                 (`codex --version`) and try again."
            )));
        }
        let mut flags = vec![];
        for f in DISABLE_FEATURES.iter().filter(|f| has(f)) {
            flags.extend(strings(&["--disable", f]));
        }
        let servers = self
            .mcp_servers(&flags)
            .await
            .ok_or_else(|| ProviderError::new(MCP_LIST_FAILED))?;
        let mut args = strings(&["app-server"]);
        args.extend(flags);
        args.extend(strings(&["-c", "web_search=\"disabled\""]));
        // Every server, also those already off: the override is the proof.
        for name in &servers {
            if !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            {
                return Err(ProviderError::new(format!(
                    "cannot turn off the Codex MCP server {} for Freefall; rename or disable it in \
                     ~/.codex/config.toml",
                    repr(name)
                )));
            }
            args.extend(["-c".into(), format!("mcp_servers.{name}.enabled=false")]);
        }
        Ok((args, servers))
    }

    /// The app-server process with its pipes, in `workdir`.
    pub(crate) fn app_server(&self, args: &[String], workdir: &Path) -> std::io::Result<tokio::process::Child> {
        self.command(args)
            .current_dir(workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    }
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(p: &Path, m: u32) {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    }

    fn install(dir: &Path) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        mode(dir, 0o755);
        let exe = dir.join("codex");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        mode(&exe, 0o755);
        exe
    }

    #[test]
    fn only_a_codex_nobody_else_can_replace_is_found() {
        let root = std::env::temp_dir().join(format!("freefall-codex-{}", std::process::id()));
        let (home, other) = (root.join("home"), root.join("other"));
        let (exe, shadow) = (install(&home.join(".local/bin")), install(&other));
        let mut cfg = Config::default();
        cfg.set_env("HOME", home.to_str().unwrap())
            .set_env("PATH", &format!("::.:{}", other.display()))
            .set_env("OPENAI_API_KEY", "sk-secret")
            .set_env("LC_ALL", "C");
        let found = find_codex(&cfg).unwrap();
        assert_eq!(found.path, exe, "a usual folder wins over PATH");
        assert_eq!(found.env.get("LC_ALL").map(String::as_str), Some("C"));
        assert!(!found.env.values().any(|v| v.contains("sk-secret")));
        assert!(!found.env["PATH"].contains("other"));

        for (path, bad) in [
            (&exe, 0o757),
            (&exe, 0o644),
            (&exe.parent().unwrap().to_path_buf(), 0o777),
        ] {
            mode(path, bad);
            assert_eq!(trusted_executable(&exe), None, "{bad:o}");
            mode(path, 0o755);
        }
        // A link is as trusted as what it points to.
        let link = home.join("link");
        std::os::unix::fs::symlink(&shadow, &link).unwrap();
        mode(&home, 0o755);
        assert_eq!(trusted_executable(&link), Some(link.clone()));
        mode(&other, 0o777);
        assert_eq!(trusted_executable(&link), None);
        assert_eq!(trusted_executable(Path::new("codex")), None);

        // An explicit path is the only one tried.
        cfg.codex_bin = "/nonexistent/codex".into();
        assert_eq!(find_codex(&cfg).unwrap_err(), INSTALL_HINT);
        let _ = std::fs::remove_dir_all(root);
    }
}
