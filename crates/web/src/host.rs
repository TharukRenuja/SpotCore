//! Host process discovery, launcher, and RAII lifecycle management for SpotCore.

use spotcore_core::Error;
#[path = "browser_discovery.rs"]
mod discovery;
use discovery::BrowserCommand;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::{Child, Command};

pub use spotcore_engine::run_embedded as run_embedded_launcher;

static EMBEDDED_LAUNCHER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Opt into supervising browser helpers through this executable.
/// Call `run_embedded_launcher` before the application's CLI and UI initialization.
/// An explicit `SPOTCORE_LAUNCHER` continues to override this choice.
pub fn enable_embedded_launcher() -> Result<(), Error> {
    if EMBEDDED_LAUNCHER.get().is_none() {
        let executable = std::env::current_exe().map_err(|error| {
            Error::Backend(format!("cannot locate application launcher: {error}"))
        })?;
        let _ = EMBEDDED_LAUNCHER.set(executable);
    }
    Ok(())
}

/// Auto prefers the system-Qt host, then the OS adapter and installed Chromium browsers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BrowserEngine {
    #[default]
    Auto,
    Qt,
    System,
    Chromium,
}

fn find_system_host(root: &Path) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("SPOTCORE_SYSTEM_ENGINE") {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    let name = format!("spotcore-system-engine{EXE_SUFFIX}");
    let mut candidates = vec![
        root.join(&name),
        PathBuf::from("target/debug").join(&name),
        PathBuf::from("target/release").join(&name),
    ];
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        candidates.insert(0, parent.join(&name));
    }
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|dir| dir.join(&name)));
    }
    candidates.into_iter().find(|path| path.is_file())
}

/// Executable suffix for the target platform.
const EXE_SUFFIX: &str = if cfg!(windows) { ".exe" } else { "" };

/// Platform filename of the Widevine CDM.
const WIDEVINE_LIB: &str = if cfg!(windows) {
    "widevinecdm.dll"
} else if cfg!(target_os = "macos") {
    "libwidevinecdm.dylib"
} else {
    "libwidevinecdm.so"
};

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Browser profile roots that can hold a `WidevineCdm` installation.
fn browser_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if cfg!(windows) {
        let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) else {
            return dirs;
        };
        for sub in [
            r"Google\Chrome\User Data",
            r"Chromium\User Data",
            r"BraveSoftware\Brave-Browser\User Data",
            r"Microsoft\Edge\User Data",
        ] {
            dirs.push(local.join(sub));
        }
        return dirs;
    }
    let Some(home) = home_dir() else {
        return dirs;
    };
    if cfg!(target_os = "macos") {
        let root = home.join("Library/Application Support");
        for sub in [
            "Google/Chrome",
            "Chromium",
            "BraveSoftware/Brave-Browser",
            "Microsoft Edge",
        ] {
            dirs.push(root.join(sub));
        }
    } else {
        let root = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        for sub in [
            "google-chrome",
            "chromium",
            "BraveSoftware/Brave-Browser",
            "microsoft-edge",
            "opera",
            "vivaldi",
        ] {
            dirs.push(root.join(sub));
        }
        dirs.push(home.join(".var/app/com.google.Chrome/config/google-chrome"));
        dirs.push(home.join(".var/app/org.chromium.Chromium/config/chromium"));
    }
    dirs
}

/// Executable names to look for, including the platform suffix.
fn host_bin_names() -> [String; 2] {
    [
        format!("spotcore-qt-engine{EXE_SUFFIX}"),
        format!("spotcore{EXE_SUFFIX}"),
    ]
}

/// Discovers the Qt backend executable on the system.
///
/// Search order:
/// 1. `SPOTCORE_ENGINE` or `SPOTCORE_HOST` environment variable
/// 2. Relative to current executable (`./spotcore-qt-engine`, `../host/qt/build/spotcore-qt-engine`)
/// 3. Current working directory (`./host/qt/build/spotcore-qt-engine`, `./spotcore-qt-engine`)
/// 4. User data directory (`<data>/spotcore/spotcore-qt-engine`)
/// 5. System `$PATH`
pub fn find_host() -> Option<PathBuf> {
    find_host_in(spotcore_core::paths::Paths::discover().ok()?.root())
}

/// Same search as [`find_host`], but reads the data directory from `root`.
fn find_host_in(root: &Path) -> Option<PathBuf> {
    find_named_host_in(root, &spotcore_core::HelperNames::default())
}

fn find_named_host_in(root: &Path, names: &spotcore_core::HelperNames) -> Option<PathBuf> {
    for env in ["SPOTCORE_ENGINE", "SPOTCORE_HOST"] {
        if let Ok(path) = std::env::var(env) {
            let p = PathBuf::from(path);
            if p.is_file() {
                return Some(p);
            }
        }
    }

    let mut bin_names = vec![format!("{}{EXE_SUFFIX}", names.engine())];
    bin_names.extend(host_bin_names());

    if let Ok(mut exe) = std::env::current_exe() {
        exe.pop();
        for name in &bin_names {
            let candidates = [
                exe.join(name),
                exe.join("host/qt/build").join(name),
                exe.join("../host/qt/build").join(name),
                exe.join("../../host/qt/build").join(name),
            ];
            for c in candidates {
                if c.is_file() {
                    return Some(c);
                }
            }
        }
    }

    for name in &bin_names {
        let cwd_candidates = [
            PathBuf::from("host/qt/build").join(name),
            PathBuf::from(".").join(name),
        ];
        for c in cwd_candidates {
            if c.is_file() {
                return Some(c.canonicalize().unwrap_or(c));
            }
        }
    }

    for name in &bin_names {
        let candidate = root.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in &bin_names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    let legacy = PathBuf::from("host/qt/build").join(format!("spotcore-engine{EXE_SUFFIX}"));
    legacy
        .is_file()
        .then(|| legacy.canonicalize().unwrap_or(legacy))
}

fn find_launcher_in(root: &Path) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("SPOTCORE_LAUNCHER") {
        return Some(PathBuf::from(path));
    }
    let name = format!("spotcore-engine{EXE_SUFFIX}");
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        candidates.push(parent.join(&name));
        candidates.push(parent.join("..").join(&name));
    }
    candidates.extend([
        root.join(&name),
        PathBuf::from("target/debug").join(&name),
        PathBuf::from("target/release").join(&name),
    ]);
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|dir| dir.join(&name)));
    }
    candidates.into_iter().find(|path| path.is_file())
}

fn engine_command(bin_path: &Path, root: &Path) -> Result<Command, Error> {
    let embedded = if std::env::var_os("SPOTCORE_LAUNCHER").is_none() {
        EMBEDDED_LAUNCHER.get()
    } else {
        None
    };
    let launcher = embedded.cloned().or_else(|| find_launcher_in(root)).ok_or_else(|| {
        Error::Backend("spotcore-engine launcher was not found; install it beside the application or set SPOTCORE_LAUNCHER".into())
    })?;
    if std::fs::canonicalize(&launcher)
        .ok()
        .zip(std::fs::canonicalize(bin_path).ok())
        .is_some_and(|(launcher, backend)| launcher == backend)
    {
        return Err(Error::InvalidInput(
            "launcher and backend paths must be different",
        ));
    }
    let mut cmd = Command::new(launcher);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW for the background supervisor.
    if embedded.is_some() {
        cmd.arg(spotcore_engine::EMBEDDED_ARGUMENT);
    }
    cmd.arg("--parent-pid")
        .arg(std::process::id().to_string())
        .arg("--backend")
        .arg(bin_path)
        .arg("--");
    Ok(cmd)
}

/// Discovers an installed Chromium-based browser (Chrome, Brave, Edge, Chromium)
/// for zero-dependency universal fallback execution.
pub fn find_system_browser() -> Option<PathBuf> {
    installed_browsers()
        .into_iter()
        .find(|command| command.args.is_empty() && !command.unsupported())
        .map(|command| command.executable)
}

fn installed_browsers() -> Vec<BrowserCommand> {
    discovery::unique(
        discovery::installed().into_iter().chain(
            known_browser_paths()
                .into_iter()
                .map(BrowserCommand::direct),
        ),
    )
}

fn known_browser_paths() -> Vec<PathBuf> {
    let mut found = Vec::new();
    if let Ok(path) = std::env::var("SPOTCORE_BROWSER") {
        let p = PathBuf::from(path);
        if p.is_file() {
            found.push(p);
        }
    }

    let names = [
        "google-chrome",
        "google-chrome-stable",
        "brave-browser",
        "brave",
        "microsoft-edge",
        "microsoft-edge-stable",
        "chromium",
        "chromium-browser",
        "chrome",
        "msedge",
        "vivaldi",
        "vivaldi-stable",
        "helium",
        "helium-browser",
        "opera",
        "opera-stable",
        "ungoogled-chromium",
    ];

    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in names {
                let candidate = dir.join(format!("{name}{EXE_SUFFIX}"));
                if candidate.is_file() {
                    found.push(candidate);
                }
            }
        }
    }

    let linux_paths = [
        "/opt/google/chrome/google-chrome",
        "/opt/brave.com/brave/brave-browser",
        "/opt/microsoft/msedge/msedge",
        "/usr/bin/google-chrome",
        "/usr/bin/brave-browser",
        "/usr/bin/microsoft-edge",
        "/usr/bin/chromium",
    ];
    for p in linux_paths {
        let path = PathBuf::from(p);
        if path.is_file() {
            found.push(path);
        }
    }

    let mac_paths = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ];
    for p in mac_paths {
        let path = PathBuf::from(p);
        if path.is_file() {
            found.push(path);
        }
    }

    if cfg!(target_os = "macos")
        && let Some(home) = home_dir()
    {
        for path in mac_paths {
            if let Ok(relative) = Path::new(path).strip_prefix("/") {
                let path = home.join(relative);
                if path.is_file() {
                    found.push(path);
                }
            }
        }
    }

    let win_fixed = [
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
    ];
    for p in win_fixed {
        let path = PathBuf::from(p);
        if path.is_file() {
            found.push(path);
        }
    }
    let win_rel = [
        r"Google\Chrome\Application\chrome.exe",
        r"Chromium\Application\chrome.exe",
        r"BraveSoftware\Brave-Browser\Application\brave.exe",
        r"Microsoft\Edge\Application\msedge.exe",
    ];
    for base in ["LOCALAPPDATA", "PROGRAMFILES", "PROGRAMFILES(X86)"] {
        let Some(root) = std::env::var_os(base) else {
            continue;
        };
        for rel in win_rel {
            let path = PathBuf::from(&root).join(rel);
            if path.is_file() {
                found.push(path);
            }
        }
    }

    let mut seen = std::collections::HashSet::new();
    found.retain(|path| seen.insert(std::fs::canonicalize(path).unwrap_or_else(|_| path.clone())));
    found
}

/// Scans a directory tree for `WidevineCdm/*/_platform_specific/<arch>/<cdm>`.
fn widevine_platform() -> String {
    let os = match std::env::consts::OS {
        "windows" => "win",
        "macos" => "mac",
        _ => "linux",
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "x86" => "x86",
        "aarch64" => "arm64",
        value => value,
    };
    format!("{os}_{arch}")
}

fn find_widevine_in_profile(profile_dir: &Path) -> Option<PathBuf> {
    let mut versions: Vec<_> = std::fs::read_dir(profile_dir.join("WidevineCdm"))
        .ok()?
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| {
            let version = entry
                .file_name()
                .to_str()?
                .split('.')
                .map(str::parse::<u64>)
                .collect::<Result<Vec<_>, _>>()
                .ok()?;
            Some((version, entry.path()))
        })
        .collect();
    versions.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, dir) in versions {
        for candidate in [
            dir.join("_platform_specific")
                .join(widevine_platform())
                .join(WIDEVINE_LIB),
            dir.join(WIDEVINE_LIB),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    [
        profile_dir
            .join("WidevineCdm/_platform_specific")
            .join(widevine_platform())
            .join(WIDEVINE_LIB),
        profile_dir.join("WidevineCdm").join(WIDEVINE_LIB),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
}

/// Candidate `WidevineCdm` roots shipped beside a Chrome/Chromium installation.
fn widevine_app_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if cfg!(windows) {
        for base in ["LOCALAPPDATA", "PROGRAMFILES", "PROGRAMFILES(X86)"] {
            let Some(base) = std::env::var_os(base).map(PathBuf::from) else {
                continue;
            };
            for relative in [
                r"Google\Chrome\Application",
                r"Microsoft\Edge\Application",
                r"BraveSoftware\Brave-Browser\Application",
            ] {
                let application = base.join(relative);
                roots.push(application.clone());
                if let Ok(versions) = std::fs::read_dir(application) {
                    roots.extend(
                        versions
                            .flatten()
                            .filter(|entry| entry.path().is_dir())
                            .map(|entry| entry.path()),
                    );
                }
            }
        }
    } else if cfg!(target_os = "macos") {
        for app in [
            "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Versions/Current/Libraries",
            "/Applications/Brave Browser.app/Contents/Frameworks/Brave Browser Framework.framework/Versions/Current/Libraries",
            "/Applications/Microsoft Edge.app/Contents/Frameworks/Microsoft Edge Framework.framework/Versions/Current/Libraries",
        ] {
            roots.push(PathBuf::from(app));
        }
    } else if !cfg!(windows) {
        for dir in [
            "/opt/google/chrome",
            "/opt/brave.com/brave",
            "/opt/microsoft/msedge",
        ] {
            roots.push(PathBuf::from(dir));
        }
    }
    roots
}

/// Discovers the Widevine Content Decryption Module library on the system.
pub fn find_widevine() -> Option<PathBuf> {
    find_widevine_in(spotcore_core::paths::Paths::discover().ok()?.root())
}

/// Same search as [`find_widevine`], but reads the standalone copy from `root`.
fn find_widevine_in(root: &Path) -> Option<PathBuf> {
    if let Ok(path) = std::env::var("SPOTCORE_WIDEVINE") {
        let p = PathBuf::from(path);
        if p.is_file() {
            return Some(p);
        }
    }

    // A copy the user placed beside the SDK data.
    let standalone = root.join(WIDEVINE_LIB);
    if standalone.is_file() {
        return Some(standalone);
    }

    let mut candidates: Vec<_> = browser_data_dirs()
        .into_iter()
        .chain(widevine_app_roots())
        .filter_map(|root| find_widevine_in_profile(&root))
        .collect();
    candidates.sort_by_key(|path| {
        path.ancestors()
            .find(|part| {
                part.parent()
                    .and_then(Path::file_name)
                    .is_some_and(|name| name == "WidevineCdm")
            })
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .and_then(|name| {
                name.split('.')
                    .map(str::parse::<u64>)
                    .collect::<Result<Vec<_>, _>>()
                    .ok()
            })
            .unwrap_or_default()
    });
    if let Some(candidate) = candidates.pop() {
        return Some(candidate);
    }

    // Flat libraries some distributions ship.
    if !cfg!(windows) {
        let system_candidates = [
            "/usr/lib/chromium/libwidevinecdm.so",
            "/usr/lib64/chromium/libwidevinecdm.so",
            "/usr/lib/chromium-browser/libwidevinecdm.so",
            "/usr/lib64/chromium-browser/libwidevinecdm.so",
        ];
        for c in system_candidates {
            let p = PathBuf::from(c);
            if p.is_file() {
                return Some(p);
            }
        }
    }

    None
}

/// Finds an ephemeral available TCP port on localhost.
pub fn find_free_port() -> Result<u16, Error> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| Error::Backend(format!("failed to bind ephemeral port: {e}")))?;
    let port = listener
        .local_addr()
        .map_err(|e| Error::Backend(format!("failed to get local addr: {e}")))?
        .port();
    drop(listener);
    Ok(port)
}

fn write_profile_json(path: &Path, value: &serde_json::Value) -> Result<(), Error> {
    use std::io::Write;
    let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(&serde_json::to_vec(value)?)?;
        file.sync_all()?;
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result.map_err(|_| Error::Backend("could not save browser configuration".into()))
}

fn prepare_chromium_drm(
    profile: &Path,
    browser: &Path,
    _library: Option<&Path>,
) -> Result<(), Error> {
    std::fs::create_dir_all(profile)
        .map_err(|_| Error::Backend("could not prepare Chromium profile".into()))?;
    #[cfg(target_os = "linux")]
    if let Some(component) = _library
        .and_then(Path::parent)
        .into_iter()
        .flat_map(|p| p.ancestors())
        .take(4)
        .find(|p| p.join("manifest.json").is_file())
    {
        let component = std::fs::canonicalize(component)
            .map_err(|_| Error::Backend("could not resolve Widevine component".into()))?;
        let directory = profile.join("WidevineCdm");
        std::fs::create_dir_all(&directory)
            .map_err(|_| Error::Backend("could not prepare Widevine registration".into()))?;
        // Chromium reads this component-root hint before starting the sandboxed CDM process.
        write_profile_json(
            &directory.join("latest-component-updated-widevine-cdm"),
            &serde_json::json!({"Path": component}),
        )?;
    }
    if browser.file_name().is_some_and(|name| {
        name.to_string_lossy()
            .to_ascii_lowercase()
            .contains("brave")
    }) {
        let state = profile.join("Local State");
        let mut value = match std::fs::metadata(&state) {
            Ok(metadata) if metadata.len() <= 8 * 1024 * 1024 => {
                serde_json::from_slice::<serde_json::Value>(
                    &std::fs::read(&state)
                        .map_err(|_| Error::Backend("could not read Brave Local State".into()))?,
                )
                .map_err(|_| Error::Backend("invalid Brave Local State".into()))?
            }
            Ok(_) => return Err(Error::Backend("Brave Local State is too large".into())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
            Err(_) => return Err(Error::Backend("could not inspect Brave Local State".into())),
        };
        if !value.is_object() || value.get("brave").is_some_and(|v| !v.is_object()) {
            return Err(Error::Backend("invalid Brave Local State structure".into()));
        }
        value["brave"]["widevine_opted_in"] = true.into();
        write_profile_json(&state, &value)?;
    }
    Ok(())
}

/// Must match the standalone Qt host's platform default.
pub fn default_profile_dir() -> PathBuf {
    spotcore_core::paths::Paths::default().profile()
}

/// An actively running SpotCore host or browser process.
/// Automatically terminates the child process when dropped.
pub struct ManagedHost {
    child: Option<Child>,
    process_group: Option<u32>,
    port: u16,
    cdp_url: String,
    is_custom_engine: bool,
    engine: BrowserEngine,
}

impl ManagedHost {
    /// The CDP URL assigned to this host instance (e.g. `http://127.0.0.1:41235`).
    pub fn cdp_url(&self) -> &str {
        &self.cdp_url
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn is_custom_engine(&self) -> bool {
        self.is_custom_engine
    }

    pub fn engine(&self) -> BrowserEngine {
        self.engine
    }

    /// Manually terminates the host child process.
    pub async fn shutdown(&mut self) -> Result<(), Error> {
        if self.engine != BrowserEngine::System {
            kill_process_group(self.process_group.take());
        }
        if let Some(child) = &mut self.child
            && child
                .try_wait()
                .map_err(|e| Error::Backend(e.to_string()))?
                .is_none()
        {
            if self.engine == BrowserEngine::System {
                match tokio::time::timeout(Duration::from_secs(15), child.wait()).await {
                    Ok(Ok(status)) if status.success() => {}
                    Ok(Ok(_)) => {
                        return Err(Error::Backend(
                            "system engine failed during shutdown".into(),
                        ));
                    }
                    _ => {
                        child
                            .kill()
                            .await
                            .map_err(|e| Error::Backend(e.to_string()))?;
                        return Err(Error::Backend(
                            "system engine did not close gracefully".into(),
                        ));
                    }
                }
            } else {
                child
                    .kill()
                    .await
                    .map_err(|e| Error::Backend(e.to_string()))?;
            }
        }
        kill_process_group(self.process_group.take());
        self.child = None;
        Ok(())
    }
}

impl Drop for ManagedHost {
    fn drop(&mut self) {
        kill_process_group(self.process_group.take());
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
        }
    }
}

fn kill_process_group(group: Option<u32>) {
    #[cfg(unix)]
    if let Some(group) = group {
        // The launcher creates a private group, including children of shell wrappers.
        unsafe {
            libc::kill(-(group as i32), libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = group;
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PreferredEngine {
    schema: u8,
    engine: String,
    command: BrowserCommand,
    helpers: bool,
    fingerprint: (u64, u64),
}

fn executable_fingerprint(path: &Path) -> Option<(u64, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos()
        .try_into()
        .ok()?;
    Some((metadata.len(), modified))
}

/// Builder and launcher for the SpotCore host process.
#[derive(Clone)]
pub struct HostLauncher {
    application_name: String,
    helper_names: spotcore_core::HelperNames,
    host_path: Option<PathBuf>,
    browser_args: Vec<String>,
    data_root: Option<PathBuf>,
    profile_dir: Option<PathBuf>,
    widevine_path: Option<PathBuf>,
    cdp_port: Option<u16>,
    no_cuts: bool,
    helpers: bool,
    defer_navigation: bool,
    engine: BrowserEngine,
    role: crate::BrowserRole,
    headless: bool,
    session_cookie: Option<String>,
}

impl std::fmt::Debug for HostLauncher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostLauncher")
            .field("host_path", &self.host_path)
            .field("data_root", &self.data_root)
            .field("profile_dir", &self.profile_dir)
            .field("widevine_path", &self.widevine_path)
            .field("cdp_port", &self.cdp_port)
            .field("headless", &self.headless)
            .field(
                "session_cookie",
                &self.session_cookie.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl Default for HostLauncher {
    fn default() -> Self {
        Self {
            application_name: "SpotCore".into(),
            helper_names: Default::default(),
            host_path: None,
            browser_args: Vec::new(),
            data_root: None,
            profile_dir: None,
            widevine_path: None,
            cdp_port: None,
            no_cuts: false,
            helpers: false,
            defer_navigation: false,
            engine: BrowserEngine::Auto,
            role: crate::BrowserRole::Playback,
            headless: true,
            session_cookie: None,
        }
    }
}

impl HostLauncher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn helper_names(mut self, names: spotcore_core::HelperNames) -> Self {
        self.helper_names = names;
        self
    }

    pub fn application_name(mut self, name: impl Into<String>) -> Self {
        self.application_name = name.into();
        self
    }

    pub fn engine(mut self, engine: BrowserEngine) -> Self {
        self.engine = engine;
        self
    }

    pub fn browser_role(mut self, role: crate::BrowserRole) -> Self {
        self.role = role;
        self
    }

    pub fn host_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.host_path = Some(path.into());
        self.browser_args.clear();
        self
    }

    pub fn profile_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.profile_dir = Some(dir.into());
        self
    }

    /// Points the profile and the engine search at a custom data root.
    pub fn data_dir(mut self, root: impl Into<PathBuf>) -> Self {
        let paths = spotcore_core::paths::Paths::new(root);
        self.data_root = Some(paths.root().to_path_buf());
        self
    }

    fn root(&self) -> Result<PathBuf, Error> {
        let paths = match &self.data_root {
            Some(root) => spotcore_core::Paths::new(root),
            None => spotcore_core::Paths::discover()?,
        };
        paths.validate()?;
        Ok(paths.resolve()?.root().to_path_buf())
    }

    pub fn widevine_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.widevine_path = Some(path.into());
        self
    }

    pub fn cdp_port(mut self, port: u16) -> Self {
        self.cdp_port = Some(port);
        self
    }

    /// Waits on a blank page until the SDK has installed its bootstrap interceptor.
    pub fn defer_navigation(mut self, enabled: bool) -> Self {
        self.defer_navigation = enabled;
        self
    }

    pub fn no_cuts(mut self, no_cuts: bool) -> Self {
        self.no_cuts = no_cuts;
        self
    }

    /// Seeds the Qt profile before navigation. System-browser fallback requires its own signed-in profile.
    pub fn session_cookie(mut self, cookie: impl Into<String>) -> Self {
        self.session_cookie = Some(cookie.into());
        self
    }

    pub fn headless(mut self, headless: bool) -> Self {
        self.headless = headless;
        self
    }

    pub async fn login(self) -> Result<(), Error> {
        self.login_with(async |_| Ok(())).await
    }

    /// Verifies the managed login, then calls the application before closing its window.
    /// Save credentials in `finish`. Failures are returned promptly and the owned
    /// window is cleaned up. The callback is never retried.
    pub async fn login_with<T, F>(self, finish: F) -> Result<T, Error>
    where
        F: std::ops::AsyncFnOnce(crate::Api) -> Result<T, Error>,
    {
        let cached = self
            .cached_candidate()
            .filter(|candidate| candidate.engine != BrowserEngine::System);
        let mut candidates = cached.clone().into_iter().collect::<Vec<_>>();
        let mut discovered = false;
        let mut failures = Vec::new();
        loop {
            for candidate in candidates.drain(..) {
                if self.automatic() && candidate.engine == BrowserEngine::System {
                    continue;
                }
                let started = async {
                    let (host, is_engine) = candidate.resolve_host()?;
                    let root = candidate.root()?;
                    let profile = candidate
                        .profile_dir
                        .clone()
                        .unwrap_or(root.join("profile"));
                    let command = BrowserCommand {
                        executable: host,
                        args: candidate.browser_args.clone(),
                    };
                    start_login(
                        &command,
                        is_engine,
                        &profile,
                        &candidate.application_name,
                        &root,
                    )
                    .await
                }
                .await;
                match started {
                    Ok((mut owned, cdp)) => {
                        // Once the window is ready, account errors and the callback must never be retried.
                        position_login(&cdp).await;
                        let root = candidate.root()?;
                        let child = owned.child.as_mut().expect("owned login process");
                        let api = wait_for_login(child, &cdp, async |cookie| {
                            let api =
                                crate::Api::from_cookie(cookie, &spotcore_core::Paths::new(&root))?;
                            api.users().me().await?;
                            Ok(api)
                        })
                        .await?;
                        return finish_login(child, &cdp, api, finish).await;
                    }
                    Err(error) => failures.push(candidate.failure(error)),
                }
            }
            if discovered {
                return Err(Self::unavailable(failures, self.role));
            }
            candidates = self
                .candidates()?
                .into_iter()
                .filter(|candidate| {
                    !cached
                        .as_ref()
                        .is_some_and(|saved| saved.same_candidate(candidate))
                })
                .collect();
            discovered = true;
        }
    }

    /// WKWebView stores account data outside the profile directory; remove its named store first.
    pub async fn forget_system_profile(root: &Path, profile: &Path) -> Result<(), Error> {
        #[cfg(target_os = "macos")]
        if profile.join("wk-store-id").is_file() {
            let host = find_system_host(root).ok_or_else(|| {
                Error::Backend(
                    "system engine is required to remove its WKWebView data store".into(),
                )
            })?;
            let mut process = engine_command(&host, root)?
                .arg("--forget")
                .arg("--profile-dir")
                .arg(profile)
                .kill_on_drop(true)
                .spawn()
                .map_err(|_| Error::Backend("cannot start system-profile cleanup".into()))?;
            let status = tokio::time::timeout(Duration::from_secs(35), process.wait())
                .await
                .map_err(|_| Error::Timeout)?
                .map_err(|_| Error::Backend("system-profile cleanup failed".into()))?;
            if !status.success() {
                return Err(Error::Backend(
                    "system data store is still in use or cleanup failed".into(),
                ));
            }
        }
        let _ = (root, profile);
        Ok(())
    }

    /// Spawns the host or fallback browser process, waits for CDP readiness, and returns a `ManagedHost`.
    pub async fn spawn(self) -> Result<ManagedHost, Error> {
        let mut failures = Vec::new();
        for candidate in self.candidates()? {
            match candidate.clone().spawn_configured().await {
                Ok(host) => return Ok(host),
                Err(error) => failures.push(candidate.failure(error)),
            }
        }
        Err(Self::unavailable(failures, self.role))
    }

    /// Seeds an SDK-owned Chromium profile over loopback CDP, never through argv.
    pub async fn seed_session(&self, host: &ManagedHost) -> Result<(), Error> {
        if host.engine() != BrowserEngine::Chromium {
            return Ok(());
        }
        let Some(cookie) = self.session_cookie.as_deref().filter(|c| !c.is_empty()) else {
            return Ok(());
        };
        if cookie.len() > 8192
            || !cookie
                .bytes()
                .all(|b| b.is_ascii_graphic() && b != b';' && b != b',')
        {
            return Err(Error::InvalidInput("invalid sp_dc cookie"));
        }
        let cdp = crate::cdp::Cdp::connect(host.cdp_url(), None, self.defer_navigation).await?;
        let value = cdp
            .request(
                "Network.setCookie",
                serde_json::json!({
                    "name": "sp_dc", "value": cookie, "url": "https://open.spotify.com/",
                    "domain": ".spotify.com", "path": "/", "secure": true, "httpOnly": true
                }),
            )
            .await
            .map_err(|_| Error::Backend("could not seed Chromium session cookie".into()))?;
        if value["success"] != true {
            return Err(Error::Backend("Chromium rejected session cookie".into()));
        }
        if !self.defer_navigation {
            cdp.request("Page.reload", serde_json::json!({})).await?;
        }
        Ok(())
    }

    pub fn automatic(&self) -> bool {
        self.engine == BrowserEngine::Auto
            && self.host_path.is_none()
            && std::env::var_os("SPOTCORE_ENGINE").is_none()
            && std::env::var_os("SPOTCORE_HOST").is_none()
    }

    /// Explicit configuration stays pinned; Auto enumerates all known candidates.
    pub fn candidates(&self) -> Result<Vec<Self>, Error> {
        if !self.automatic() {
            return Ok(self.process_modes());
        }
        let root = self.root()?;
        if let Some(path) = std::env::var_os("SPOTCORE_BROWSER") {
            let command = BrowserCommand::direct(PathBuf::from(path));
            if !command.available() {
                return Err(Error::InvalidInput(
                    "SPOTCORE_BROWSER must name an executable browser file",
                ));
            }
            return Ok(self.browser_candidate(&root, command).process_modes());
        }
        let mut system = self.clone().engine(BrowserEngine::System);
        if system.profile_dir.is_none() {
            system.profile_dir = Some(root.join("profiles/system"));
        }
        let mut qt = self.clone().engine(BrowserEngine::Qt);
        qt.host_path = find_named_host_in(&root, &self.helper_names);
        let mut candidates = vec![qt, system];
        let browsers = installed_browsers();
        if browsers.is_empty() {
            candidates.push(self.clone().engine(BrowserEngine::Chromium));
        } else {
            candidates.extend(
                browsers
                    .into_iter()
                    .map(|command| self.browser_candidate(&root, command)),
            );
        }
        Ok(candidates
            .into_iter()
            .flat_map(|candidate| candidate.process_modes())
            .collect())
    }

    fn browser_candidate(&self, root: &Path, command: BrowserCommand) -> Self {
        let mut candidate = self.clone().engine(BrowserEngine::Chromium);
        if candidate.profile_dir.is_none() {
            candidate.profile_dir = Some(root.join("profiles/chromium").join(command.identity()));
        }
        candidate.host_path = Some(command.executable);
        candidate.browser_args = command.args;
        candidate
    }

    fn preference_file(&self) -> Result<PathBuf, Error> {
        let role = match self.role {
            crate::BrowserRole::Playback => "playback",
            crate::BrowserRole::Services => "services",
        };
        Ok(self.root()?.join(format!("preferred-engine-{role}.json")))
    }

    /// The last fully initialized engine. Does not enumerate or launch installed browsers.
    /// Explicit engine, host and browser overrides always take precedence.
    pub fn cached_candidate(&self) -> Option<Self> {
        if !self.automatic() || std::env::var_os("SPOTCORE_BROWSER").is_some() {
            return None;
        }
        let file = self.preference_file().ok()?;
        if std::fs::metadata(&file).ok()?.len() > 64 * 1024 {
            return None;
        }
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(file)
            .ok()?
            .take(64 * 1024 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() > 64 * 1024 {
            return None;
        }
        let saved: PreferredEngine = serde_json::from_slice(&bytes).ok()?;
        if saved.schema != 1 || !saved.command.available() {
            return None;
        }
        let engine = match saved.engine.as_str() {
            "chromium" => BrowserEngine::Chromium,
            "qt" => BrowserEngine::Qt,
            "system" => BrowserEngine::System,
            _ => return None,
        };
        if executable_fingerprint(&saved.command.executable)? != saved.fingerprint {
            log::debug!(
                "Preferred browser executable changed; revalidating its startup capabilities"
            );
        }
        let mut candidate = if engine == BrowserEngine::Chromium {
            self.browser_candidate(&self.root().ok()?, saved.command)
        } else {
            let mut candidate = self
                .clone()
                .engine(engine)
                .host_path(saved.command.executable);
            if engine == BrowserEngine::System && candidate.profile_dir.is_none() {
                candidate.profile_dir = Some(self.root().ok()?.join("profiles/system"));
            }
            candidate
        };
        candidate.helpers = saved.helpers;
        Some(candidate)
    }

    /// Remembers a candidate only after the caller has verified session and role capabilities.
    /// Persistence is best effort and never turns a working session into a startup error.
    pub fn remember_candidate(&self, candidate: &Self) {
        if !self.automatic() || std::env::var_os("SPOTCORE_BROWSER").is_some() {
            return;
        }
        let saved = (|| {
            let (path, _) = candidate.resolve_host().ok()?;
            let executable = std::path::absolute(path).ok()?;
            let fingerprint = executable_fingerprint(&executable)?;
            let engine = match candidate.engine {
                BrowserEngine::Chromium => "chromium",
                BrowserEngine::Qt => "qt",
                BrowserEngine::System => "system",
                BrowserEngine::Auto => return None,
            };
            Some(PreferredEngine {
                schema: 1,
                engine: engine.into(),
                command: BrowserCommand {
                    executable,
                    args: candidate.browser_args.clone(),
                },
                helpers: candidate.helpers,
                fingerprint,
            })
        })();
        if let Some(saved) = saved {
            let result = self.preference_file().and_then(|file| {
                let value = serde_json::to_value(saved)
                    .map_err(|error| Error::Backend(error.to_string()))?;
                write_profile_json(&file, &value)
            });
            if let Err(error) = result {
                log::warn!("Could not remember the initialized browser engine: {error}");
            }
        }
    }

    /// Identifies one concrete launch attempt, including Linux process mode and wrapper arguments.
    pub fn same_candidate(&self, other: &Self) -> bool {
        self.engine == other.engine
            && self.host_path == other.host_path
            && self.browser_args == other.browser_args
            && self.helpers == other.helpers
    }

    fn process_modes(&self) -> Vec<Self> {
        if cfg!(target_os = "linux")
            && self.role == crate::BrowserRole::Playback
            && self.engine != BrowserEngine::System
            && !self.helpers
        {
            let mut fallback = self.clone();
            fallback.helpers = true;
            vec![self.clone(), fallback]
        } else {
            vec![self.clone()]
        }
    }

    pub fn failure(&self, cause: Error) -> spotcore_core::EngineFailure {
        spotcore_core::EngineFailure {
            engine: format!(
                "{:?} ({})",
                self.engine,
                if cfg!(target_os = "linux")
                    && self.engine != BrowserEngine::System
                    && self.role == crate::BrowserRole::Playback
                    && !self.helpers
                {
                    "prefer single process"
                } else {
                    "helpers allowed"
                }
            ),
            path: self.resolve_host().ok().map(|(path, _)| path),
            cause: Box::new(cause),
        }
    }

    pub fn unavailable(
        attempts: Vec<spotcore_core::EngineFailure>,
        role: crate::BrowserRole,
    ) -> Error {
        let mut requirements = vec![
            "Install a supported Chromium browser, or spotcore-qt-engine plus the system Qt6 WebEngine runtime and resources".into(),
            "Explicit backend and runtime paths can be supplied by the application".into(),
        ];
        if EMBEDDED_LAUNCHER.get().is_none() || std::env::var_os("SPOTCORE_LAUNCHER").is_some() {
            requirements.push(
                "Install the spotcore-engine launcher; SPOTCORE_LAUNCHER can specify its path"
                    .into(),
            );
        }
        if role == crate::BrowserRole::Playback {
            requirements.push("Playback requires working Widevine EME and AAC decoding; OS adapters currently support services only".into());
        }
        Error::NoCompatibleEngine {
            attempts,
            requirements,
        }
    }

    /// Starts exactly this candidate; the unified builder coordinates DRM-aware retries.
    pub async fn spawn_configured(self) -> Result<ManagedHost, Error> {
        if self.engine == BrowserEngine::System && self.role == crate::BrowserRole::Playback {
            return Err(Error::Unsupported);
        }
        let paths = spotcore_core::Paths::new(self.root()?);
        paths
            .prepare()
            .map_err(|e| Error::Backend(format!("cannot prepare data directory: {e}")))?;
        let (bin_path, is_custom_engine) = self.resolve_host()?;
        if !bin_path.is_file() {
            return Err(Error::Backend(
                "selected backend executable does not exist".into(),
            ));
        }

        // Retry ephemeral-port races; never substitute an explicitly requested port.
        let attempts = if self.cdp_port.is_some() { 1 } else { 3 };
        let mut last_error = Error::Timeout;

        for _ in 0..attempts {
            let port = match self.cdp_port {
                Some(port) => port,
                None => find_free_port()?,
            };

            let mut cmd = self.command(&bin_path, is_custom_engine, port)?;
            cmd.stdout(Stdio::null());
            cmd.stderr(Stdio::inherit());

            let mut child = cmd.spawn().map_err(|e| {
                Error::Backend(format!(
                    "failed to spawn playback engine ({}): {e}",
                    bin_path.display()
                ))
            })?;

            let process_group = if cfg!(unix) { child.id() } else { None };
            let cdp_url = format!("http://127.0.0.1:{port}");
            match wait_for_cdp_ready(
                &cdp_url,
                &mut child,
                is_custom_engine,
                self.defer_navigation && self.engine != BrowserEngine::System,
                Duration::from_secs(14),
            )
            .await
            {
                Ok(()) => {
                    return Ok(ManagedHost {
                        child: Some(child),
                        process_group,
                        port,
                        cdp_url,
                        is_custom_engine,
                        engine: if self.engine == BrowserEngine::System {
                            BrowserEngine::System
                        } else if is_custom_engine {
                            BrowserEngine::Qt
                        } else {
                            BrowserEngine::Chromium
                        },
                    });
                }
                Err(e) => {
                    kill_process_group(process_group);
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    last_error = e;
                }
            }
        }

        Err(last_error)
    }

    fn resolve_host(&self) -> Result<(PathBuf, bool), Error> {
        if self.engine == BrowserEngine::System
            && !cfg!(any(windows, target_os = "macos", target_os = "linux"))
        {
            return Err(Error::Unsupported);
        }
        if let Some(path) = &self.host_path {
            return Ok((path.clone(), self.engine != BrowserEngine::Chromium));
        }
        let found = match self.engine {
            BrowserEngine::Auto => find_named_host_in(&self.root()?, &self.helper_names)
                .map(|path| (path, true))
                .or_else(|| find_system_browser().map(|path| (path, false))),
            BrowserEngine::Qt => {
                find_named_host_in(&self.root()?, &self.helper_names).map(|path| (path, true))
            }
            BrowserEngine::Chromium => find_system_browser().map(|path| (path, false)),
            BrowserEngine::System => find_system_host(&self.root()?).map(|path| (path, true)),
        };
        found.ok_or_else(|| Error::Backend("selected browser engine was not found; configure its host path or install its runtime".into()))
    }

    /// Builds the child command for one launch attempt.
    fn command(
        &self,
        bin_path: &Path,
        is_custom_engine: bool,
        port: u16,
    ) -> Result<Command, Error> {
        let root = self.root()?;
        if self.role == crate::BrowserRole::Playback
            && self.widevine_path.is_none()
            && let Some(path) = std::env::var_os("SPOTCORE_WIDEVINE")
            && !Path::new(&path).is_file()
        {
            return Err(Error::InvalidInput(
                "SPOTCORE_WIDEVINE does not name a library file",
            ));
        }
        let profile = self
            .profile_dir
            .clone()
            .unwrap_or_else(|| root.join("profile"));
        if profile.as_os_str().is_empty() {
            return Err(Error::InvalidInput("profile directory is empty"));
        }
        let profile = std::path::absolute(profile)
            .map_err(|e| Error::Backend(format!("cannot resolve profile directory: {e}")))?;
        if self.role == crate::BrowserRole::Playback
            && let Some(path) = self.widevine_path.as_ref()
            && !path.is_file()
        {
            return Err(Error::InvalidInput(
                "configured Widevine library does not exist",
            ));
        }
        if !is_custom_engine
            && (BrowserCommand {
                executable: bin_path.to_owned(),
                args: self.browser_args.clone(),
            })
            .unsupported()
        {
            return Err(Error::Backend(
                "installed browser does not support the Chromium CDP/profile integration".into(),
            ));
        }
        let mut cmd = engine_command(bin_path, &root)?;
        if !is_custom_engine {
            if bin_path.file_name().is_some_and(|name| name == "flatpak")
                && self.browser_args.first().is_some_and(|arg| arg == "run")
            {
                cmd.arg("run")
                    .arg(format!("--filesystem={}", profile.display()))
                    .args(self.browser_args.iter().skip(1));
            } else {
                cmd.args(&self.browser_args);
            }
        }
        cmd.env("SPOTCORE_APP_NAME", &self.application_name);

        if is_custom_engine {
            if self.helpers && self.engine != BrowserEngine::System {
                cmd.arg("--multi-process");
            }
            if self.defer_navigation && self.engine != BrowserEngine::System {
                cmd.env("SPOTCORE_DEFER_PAGE", "1");
            }
            cmd.arg("--profile-dir").arg(&profile);
            cmd.arg("--cdp-port").arg(port.to_string());
            // The engine exits with its owning process.
            cmd.arg("--parent-pid").arg(std::process::id().to_string());

            if self.role == crate::BrowserRole::Playback
                && let Some(widevine) = self
                    .widevine_path
                    .clone()
                    .or_else(|| find_widevine_in(&root))
            {
                cmd.arg("--widevine").arg(widevine);
            }

            if self.no_cuts {
                cmd.arg("--no-cuts");
            }
            if self.engine == BrowserEngine::System && !self.headless {
                cmd.arg("--visible");
            }

            if self.role == crate::BrowserRole::Services && self.engine != BrowserEngine::System {
                cmd.arg("--services-only");
            }

            // Keep the session cookie out of argv.
            if let Some(cookie) = self.session_cookie.as_deref().filter(|c| !c.is_empty()) {
                cmd.env("SPOTCORE_SP_DC", cookie);
            }

            if self.headless && self.engine != BrowserEngine::System {
                cmd.env("QT_QPA_PLATFORM", "offscreen");
                cmd.env("QT_OPENGL", "software");
                cmd.env("QT_QPA_OFFSCREEN_NO_GLX", "1");
            }
        } else {
            if self.role == crate::BrowserRole::Playback {
                let library = self
                    .widevine_path
                    .clone()
                    .or_else(|| find_widevine_in(&root));
                prepare_chromium_drm(&profile, bin_path, library.as_deref())?;
            }
            if self.headless {
                cmd.arg("--headless=new");
            }
            cmd.arg(format!("--remote-debugging-port={port}"));
            cmd.arg(format!("--user-data-dir={}", profile.display()));
            if cfg!(target_os = "linux")
                && self.role == crate::BrowserRole::Playback
                && !self.helpers
            {
                cmd.arg("--single-process");
                cmd.arg("--no-sandbox");
            }
            cmd.arg("--disable-gpu");
            cmd.arg("--enable-low-end-device-mode");
            cmd.arg("--disable-extensions");
            cmd.arg("--disable-sync");
            cmd.arg("--disable-background-networking");
            cmd.arg("--disable-default-apps");
            cmd.arg("--no-default-browser-check");
            cmd.arg("--no-pings");
            cmd.arg(if self.defer_navigation {
                "about:blank"
            } else {
                "https://open.spotify.com"
            });
        }

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.as_std_mut().process_group(0);
        }

        // On Linux, bind child lifetime to parent using PR_SET_PDEATHSIG
        #[cfg(target_os = "linux")]
        unsafe {
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }

        Ok(cmd)
    }
}

// Verify process lifetime and engine identity; an open port alone proves neither.
async fn wait_for_cdp_ready(
    endpoint: &str,
    child: &mut Child,
    expect_engine: bool,
    allow_blank: bool,
    timeout: Duration,
) -> Result<(), Error> {
    let base = endpoint.trim_end_matches('/');
    let list_url = format!("{base}/json/list");
    let version_url = format!("{base}/json/version");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(500))
        .build()
        .map_err(|e| Error::Backend(format!("failed to build HTTP client: {e}")))?;

    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if let Some(status) = child
            .try_wait()
            .map_err(|e| Error::Backend(format!("failed to poll playback engine: {e}")))?
        {
            return Err(Error::Backend(format!(
                "playback engine exited before CDP was ready: {status}"
            )));
        }

        if let Ok(res) = client.get(&list_url).send().await
            && res.status().is_success()
            && let Ok(targets) = res.json::<Vec<serde_json::Value>>().await
        {
            let has_spotify = targets.iter().any(|t| {
                t["type"] == "page"
                    && t["url"].as_str().is_some_and(|u| {
                        crate::cdp::is_spotify_page(u) || (allow_blank && u == "about:blank")
                    })
            });
            if has_spotify {
                if expect_engine {
                    verify_engine_identity(&client, &version_url, endpoint).await?;
                }
                return Ok(());
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    Err(Error::Timeout)
}

/// Refuses a CDP endpoint that is not the `spotcore-engine` this process spawned.
async fn verify_engine_identity(
    client: &reqwest::Client,
    version_url: &str,
    endpoint: &str,
) -> Result<(), Error> {
    let browser = match client.get(version_url).send().await {
        Ok(res) if res.status().is_success() => res
            .json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|value| value["Browser"].as_str().map(str::to_owned)),
        _ => None,
    }
    .unwrap_or_default();

    if browser.starts_with("spotcore-engine") {
        Ok(())
    } else {
        Err(Error::Backend(format!(
            "CDP endpoint {endpoint} answered as {browser:?}, not the spotcore-engine this process spawned"
        )))
    }
}

/// Spawns an interactive login window using the engine binary and awaits completion.
pub async fn login_interactive(
    host_path: Option<&Path>,
    profile_dir: Option<&Path>,
) -> Result<(), Error> {
    let mut launcher = HostLauncher::new();
    if let Some(path) = host_path {
        launcher = launcher.engine(BrowserEngine::Qt).host_path(path);
    }
    if let Some(profile) = profile_dir {
        launcher = launcher.profile_dir(profile);
    }
    launcher.login().await
}

const LOGIN_URL: &str =
    "https://accounts.spotify.com/login?continue=https%3A%2F%2Fopen.spotify.com%2F";

fn login_bounds(screen: &serde_json::Value) -> Option<serde_json::Value> {
    let available_width = screen["width"].as_i64()?.clamp(1, 100_000);
    let available_height = screen["height"].as_i64()?.clamp(1, 100_000);
    let width = (available_width - 32).clamp(1, 520);
    let height = (available_height - 32).clamp(1, 720);
    Some(serde_json::json!({
        "left": screen["left"].as_i64().unwrap_or(0) + (available_width - width) / 2,
        "top": screen["top"].as_i64().unwrap_or(0) + (available_height - height) / 2,
        "width": width, "height": height, "windowState":"normal"
    }))
}

async fn position_login(cdp: &crate::cdp::Cdp) {
    let _ = tokio::time::timeout(Duration::from_secs(3), async {
        let window = cdp.request("Browser.getWindowForTarget", serde_json::json!({})).await?;
        let screen = cdp.request("Runtime.evaluate", serde_json::json!({
            "expression":"({left:screen.availLeft||0,top:screen.availTop||0,width:screen.availWidth,height:screen.availHeight})",
            "returnByValue":true
        })).await?;
        if let (Some(window_id), Some(bounds)) = (window["windowId"].as_i64(), login_bounds(&screen["result"]["value"])) {
            cdp.request("Browser.setWindowBounds", serde_json::json!({"windowId":window_id,"bounds":bounds})).await?;
        }
        Ok::<_, Error>(())
    }).await;
}

fn login_command(
    browser: &BrowserCommand,
    root: &Path,
    profile: &Path,
    is_engine: bool,
    application_name: &str,
    port: u16,
) -> Result<Command, Error> {
    let mut cmd = engine_command(&browser.executable, root)?;
    if !is_engine {
        if browser.unsupported() {
            return Err(Error::Backend(
                "browser does not support Chromium login integration".into(),
            ));
        }
        if browser
            .executable
            .file_name()
            .is_some_and(|name| name == "flatpak")
            && browser.args.first().is_some_and(|arg| arg == "run")
        {
            cmd.arg("run")
                .arg(format!("--filesystem={}", profile.display()))
                .args(browser.args.iter().skip(1));
        } else {
            cmd.args(&browser.args);
        }
    }
    cmd.env("SPOTCORE_APP_NAME", application_name);
    if is_engine {
        cmd.args(["--login", "--verified-login", "--profile-dir"])
            .arg(profile)
            .arg("--cdp-port")
            .arg(port.to_string());
    } else {
        cmd.arg(format!("--user-data-dir={}", profile.display()))
            .arg(format!("--remote-debugging-port={port}"))
            .args([
                "--remote-debugging-address=127.0.0.1",
                "--no-first-run",
                "--no-default-browser-check",
                "--window-size=520,720",
            ])
            .arg(format!("--app={LOGIN_URL}"));
    }
    cmd.kill_on_drop(true)
        .stdin(if is_engine {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    Ok(cmd)
}

async fn start_login(
    browser: &BrowserCommand,
    is_engine: bool,
    profile: &Path,
    application_name: &str,
    root: &Path,
) -> Result<(ManagedHost, crate::cdp::Cdp), Error> {
    spotcore_core::Paths::new(profile)
        .prepare()
        .map_err(|_| Error::Backend("cannot prepare the isolated login profile".into()))?;
    let port = find_free_port()?;
    let mut cmd = login_command(browser, root, profile, is_engine, application_name, port)?;
    let child = cmd.spawn().map_err(|error| {
        Error::Backend(format!(
            "failed to spawn managed login window {}: {error}",
            browser.executable.display()
        ))
    })?;
    let mut owned = ManagedHost {
        process_group: if cfg!(unix) { child.id() } else { None },
        child: Some(child),
        port,
        cdp_url: format!("http://127.0.0.1:{port}"),
        is_custom_engine: is_engine,
        engine: if is_engine {
            BrowserEngine::Qt
        } else {
            BrowserEngine::Chromium
        },
    };
    let child = owned.child.as_mut().expect("owned login process");
    let endpoint = format!("http://127.0.0.1:{port}");
    let startup_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let cdp = loop {
        if tokio::time::Instant::now() >= startup_deadline {
            return Err(Error::Backend("The sign-in window did not become ready. Check the installed browser helper and try again.".into()));
        }
        if let Some(status) = child.try_wait().map_err(|_| Error::Disconnected)? {
            return Err(Error::Backend(format!(
                "managed login browser exited before CDP became ready: {status}"
            )));
        }
        if let Ok(Ok(cdp)) = tokio::time::timeout(
            Duration::from_secs(2),
            crate::cdp::Cdp::connect_login(&endpoint),
        )
        .await
        {
            break cdp;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    Ok((owned, cdp))
}

async fn wait_for_login<T>(
    child: &mut Child,
    cdp: &crate::cdp::Cdp,
    mut verify: impl std::ops::AsyncFnMut(String) -> Result<T, Error>,
) -> Result<T, Error> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10 * 60);
    let mut failures = 0;
    loop {
        let cookie = tokio::select! {
            _ = child.wait() => return Err(Error::NotAuthenticated),
            _ = cdp.closed() => return Err(Error::Disconnected),
            _ = tokio::time::sleep_until(deadline) => return Err(Error::Backend("The sign-in window timed out. Try signing in again.".into())),
            result = tokio::time::timeout(Duration::from_secs(10), cdp.session_cookie()) => result,
        };
        let result = match cookie {
            Ok(Ok(cookie)) => {
                tokio::select! {
                    _ = child.wait() => return Err(Error::NotAuthenticated),
                    _ = cdp.closed() => return Err(Error::Disconnected),
                    _ = tokio::time::sleep_until(deadline) => return Err(Error::Backend("The sign-in window timed out. Try signing in again.".into())),
                    result = tokio::time::timeout(Duration::from_secs(60), verify(cookie)) => Some(result.unwrap_or(Err(Error::Timeout))),
                }
            }
            Ok(Err(Error::Disconnected)) => return Err(Error::Disconnected),
            // Redirects can temporarily prevent reading cookies before sign-in finishes.
            Ok(Err(_)) | Err(_) => None,
        };
        match result {
            Some(Ok(value)) => return Ok(value),
            None => {}
            Some(Err(error)) => {
                failures += 1;
                if failures >= 3 {
                    return Err(Error::Backend(format!(
                        "Could not verify the Spotify sign-in after three attempts: {error}. Check your connection and try again."
                    )));
                }
            }
        }
        tokio::select! {
            _ = child.wait() => return Err(Error::NotAuthenticated),
            _ = cdp.closed() => return Err(Error::Disconnected),
            _ = tokio::time::sleep(Duration::from_secs(2)) => {},
        }
    }
}

async fn finish_login<T, F>(
    child: &mut Child,
    cdp: &crate::cdp::Cdp,
    api: crate::Api,
    finish: F,
) -> Result<T, Error>
where
    F: std::ops::AsyncFnOnce(crate::Api) -> Result<T, Error>,
{
    let value = tokio::time::timeout(Duration::from_secs(30), finish(api)).await
        .map_err(|_| Error::Backend("Saving the verified account timed out. Check your connection and credential store, then try again.".into()))??;
    if let Some(input) = child.stdin.as_mut() {
        use tokio::io::AsyncWriteExt;
        let _ = input.write_all(b"complete\n").await;
    }
    let _ = tokio::time::timeout(
        Duration::from_secs(5),
        cdp.request("Browser.close", serde_json::json!({})),
    )
    .await;
    if !matches!(
        tokio::time::timeout(Duration::from_secs(5), child.wait()).await,
        Ok(Ok(_))
    ) {
        // The account is saved; an unresponsive helper must not delay success indefinitely.
        kill_process_group(if cfg!(unix) { child.id() } else { None });
        let _ = tokio::time::timeout(Duration::from_secs(3), child.kill()).await;
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    async fn login_protocol(
        log: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
    ) -> crate::cdp::Cdp {
        login_protocol_with_cookie_failures(log, 0).await
    }

    #[cfg(unix)]
    async fn login_protocol_with_cookie_failures(
        log: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
        mut failures: usize,
    ) -> crate::cdp::Cdp {
        use futures_util::{SinkExt, StreamExt};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_tungstenite::tungstenite::Message;
        let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", http.local_addr().unwrap());
        let websocket = format!("ws://{}/devtools/page/login", ws.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut stream, _) = http.accept().await.unwrap();
            let mut buffer = [0; 4096];
            let read = stream
                .read(&mut buffer)
                .await
                .expect("client sent a request");
            assert!(read > 0, "client sent an empty request");
            let body = serde_json::json!([{"id":"login","type":"page","url":"https://accounts.spotify.com/login","webSocketDebuggerUrl":websocket}]).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        tokio::spawn(async move {
            let (stream, _) = ws.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = socket.next().await {
                let packet: serde_json::Value = serde_json::from_str(&text).unwrap();
                if packet["method"] == "Browser.close" {
                    log.lock().unwrap().push("close");
                }
                if packet["method"] == "Network.getCookies" && failures > 0 {
                    failures -= 1;
                    let reply = serde_json::json!({"id":packet["id"],"error":{"code":-32000,"message":"navigation in progress"}});
                    if socket
                        .send(Message::Text(reply.to_string().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
                let result = if packet["method"] == "Network.getCookies" {
                    serde_json::json!({"cookies":[{"name":"sp_dc","domain":".spotify.com","value":"test-cookie"}]})
                } else {
                    serde_json::json!({})
                };
                let reply = serde_json::json!({"id":packet["id"],"result":result});
                if socket
                    .send(Message::Text(reply.to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        crate::cdp::Cdp::connect_login(&endpoint).await.unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_login_closes_only_after_the_save_callback_succeeds() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let cdp = login_protocol(log.clone()).await;
        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", "read completion; test \"$completion\" = complete"])
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let api = crate::Api::from_cookie(
            "test-cookie",
            &spotcore_core::Paths::new(scratch("login-save")),
        )
        .unwrap();
        let result = finish_login(&mut child, &cdp, api, async |_| {
            log.lock().unwrap().push("saved");
            Ok(())
        })
        .await;
        assert!(result.is_ok());
        assert_eq!(*log.lock().unwrap(), ["saved", "close"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_login_returns_save_failure_without_waiting_for_manual_close() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let cdp = login_protocol(log.clone()).await;
        let mut child = tokio::process::Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let api = crate::Api::from_cookie(
            "test-cookie",
            &spotcore_core::Paths::new(scratch("login-save-failure")),
        )
        .unwrap();
        let result: Result<(), Error> = tokio::time::timeout(
            Duration::from_secs(1),
            finish_login(&mut child, &cdp, api, async |_| {
                log.lock().unwrap().push("save failed");
                Err(Error::Backend("credential store unavailable".into()))
            }),
        )
        .await
        .expect("save failure waited for window closure");
        assert!(result.is_err());
        assert_eq!(*log.lock().unwrap(), ["save failed"]);
        child.kill().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn closing_login_transport_stops_verification_while_process_remains_alive() {
        let cdp = login_protocol(Default::default()).await;
        let mut child = Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (started, waiting) = tokio::sync::oneshot::channel();
        let mut started = Some(started);
        let verification = wait_for_login(&mut child, &cdp, async |_| {
            started.take().unwrap().send(()).unwrap();
            std::future::pending::<Result<(), Error>>().await
        });
        let close = async {
            waiting.await.unwrap();
            cdp.close().await;
        };
        let (result, _) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(2), verification),
            close
        );
        assert!(matches!(result.unwrap(), Err(Error::Disconnected)));
        assert!(child.try_wait().unwrap().is_none());
        child.kill().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn login_verification_can_take_longer_than_cookie_read_timeout() {
        let cdp = login_protocol(Default::default()).await;
        let mut child = Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut attempts = 0;
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            wait_for_login(&mut child, &cdp, async |_| {
                attempts += 1;
                tokio::time::sleep(Duration::from_secs(11)).await;
                Ok::<_, Error>(())
            }),
        )
        .await
        .unwrap();
        assert!(result.is_ok());
        assert_eq!(attempts, 1);
        child.kill().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn interactive_cookie_failures_do_not_consume_verification_retries() {
        let cdp = login_protocol_with_cookie_failures(Default::default(), 3).await;
        let mut child = Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut attempts = 0;
        let result = tokio::time::timeout(
            Duration::from_secs(9),
            wait_for_login(&mut child, &cdp, async |_| {
                attempts += 1;
                Ok::<_, Error>(())
            }),
        )
        .await
        .unwrap();
        assert!(result.is_ok());
        assert_eq!(attempts, 1);
        child.kill().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn login_verification_stops_after_three_network_failures() {
        let cdp = login_protocol(Default::default()).await;
        let mut child = Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut attempts = 0;
        let result = tokio::time::timeout(
            Duration::from_secs(7),
            wait_for_login(&mut child, &cdp, async |_| {
                attempts += 1;
                Err::<(), _>(Error::Backend("simulated offline verification".into()))
            }),
        )
        .await
        .expect("verification retried indefinitely");
        assert_eq!(attempts, 3);
        assert!(result.unwrap_err().to_string().contains("three attempts"));
        child.kill().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn saved_login_succeeds_even_if_browser_ignores_graceful_close() {
        let cdp = login_protocol(Default::default()).await;
        let mut child = Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let api = crate::Api::from_cookie(
            "test-cookie",
            &spotcore_core::Paths::new(scratch("login-stubborn")),
        )
        .unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(9),
            finish_login(&mut child, &cdp, api, async |_| Ok("saved")),
        )
        .await
        .expect("successful login waited indefinitely");
        assert_eq!(result.unwrap(), "saved");
        assert!(child.try_wait().unwrap().is_some());
    }

    #[test]
    fn branded_login_helper_uses_engine_flags_instead_of_chromium_flags() {
        let root = scratch("branded-login-command");
        std::fs::create_dir_all(&root).unwrap();
        let backend = root.join("spotdesk-engine");
        std::fs::write(&backend, "helper").unwrap();
        std::fs::write(
            root.join(format!("spotcore-engine{EXE_SUFFIX}")),
            "launcher",
        )
        .unwrap();
        let engine = login_command(
            &BrowserCommand::direct(backend.clone()),
            &root,
            &root.join("profile"),
            true,
            "SpotDesk",
            1234,
        )
        .unwrap();
        let args: Vec<_> = engine
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(args.iter().any(|arg| arg == "--verified-login"));
        assert!(!args.iter().any(|arg| arg.starts_with("--user-data-dir=")));
        let browser = login_command(
            &BrowserCommand::direct(backend.clone()),
            &root,
            &root.join("profile"),
            false,
            "SpotDesk",
            1234,
        )
        .unwrap();
        let args: Vec<_> = browser
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(!args.iter().any(|arg| arg == "--verified-login"));
        assert!(args.iter().any(|arg| arg.starts_with("--user-data-dir=")));
        let wrapped = login_command(
            &BrowserCommand {
                executable: PathBuf::from("flatpak"),
                args: vec!["run".into(), "org.example.Browser".into()],
            },
            &root,
            &root.join("profile"),
            false,
            "SpotDesk",
            1234,
        )
        .unwrap();
        let args: Vec<_> = wrapped
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let app = args
            .iter()
            .position(|arg| arg == "org.example.Browser")
            .unwrap();
        assert!(args[app - 1].starts_with("--filesystem="));
        assert!(args[app + 1].starts_with("--user-data-dir="));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn login_window_is_centred_and_clamped_to_its_screen() {
        let bounds =
            login_bounds(&serde_json::json!({"left":-1920,"top":0,"width":1920,"height":1080}))
                .unwrap();
        assert_eq!(bounds["left"], -1220);
        assert_eq!(bounds["top"], 180);
        assert_eq!(bounds["width"], 520);
        assert_eq!(bounds["height"], 720);
        let small = login_bounds(&serde_json::json!({"width":400,"height":600})).unwrap();
        assert_eq!(small["width"], 368);
        assert_eq!(small["height"], 568);
        assert!(login_bounds(&serde_json::json!({})).is_none());
    }

    #[test]
    fn embedded_launcher_routing_honours_explicit_overrides() {
        const MODE: &str = "SPOTCORE_EMBEDDED_LAUNCHER_TEST";
        if let Ok(mode) = std::env::var(MODE) {
            enable_embedded_launcher().unwrap();
            enable_embedded_launcher().unwrap();
            let root = scratch("embedded-routing");
            let backend = root.join("backend");
            std::fs::write(&backend, b"fixture").unwrap();
            let command = engine_command(&backend, &root).unwrap();
            let command = command.as_std();
            assert_eq!(command.get_program(), std::env::current_exe().unwrap());
            assert_eq!(
                command.get_args().next().unwrap(),
                if mode == "embedded" {
                    spotcore_engine::EMBEDDED_ARGUMENT
                } else {
                    "--parent-pid"
                }
            );
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        // Isolate the process-wide opt-in from other discovery tests.
        let executable = std::env::current_exe().unwrap();
        for mode in ["embedded", "external"] {
            let mut child = std::process::Command::new(&executable);
            child
                .args([
                    "--exact",
                    "host::tests::embedded_launcher_routing_honours_explicit_overrides",
                ])
                .env(MODE, mode)
                .env_remove("SPOTCORE_LAUNCHER");
            if mode == "external" {
                child.env("SPOTCORE_LAUNCHER", &executable);
            }
            let output = child.output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
        }
    }

    #[test]
    fn host_receives_application_branding() {
        let root = scratch("application-name");
        let command = HostLauncher::new()
            .data_dir(&root)
            .application_name("Spotifast")
            .browser_role(crate::BrowserRole::Services)
            .command(Path::new("spotcore-engine"), true, 1234)
            .unwrap();
        assert!(
            command
                .as_std()
                .get_envs()
                .any(|(key, value)| key == "SPOTCORE_APP_NAME"
                    && value == Some(std::ffi::OsStr::new("Spotifast")))
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn chromium_defers_its_first_navigation_only_when_requested() {
        for deferred in [false, true] {
            let root = scratch("deferred-chromium");
            let command = HostLauncher::new()
                .data_dir(&root)
                .browser_role(crate::BrowserRole::Services)
                .defer_navigation(deferred)
                .command(Path::new("chromium"), false, 1234)
                .unwrap();
            let arguments: Vec<_> = command.as_std().get_args().collect();
            assert_eq!(
                arguments.last().unwrap().to_str().unwrap(),
                if deferred {
                    "about:blank"
                } else {
                    "https://open.spotify.com"
                }
            );
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn services_mode_does_not_require_or_forward_widevine() {
        let root = scratch("service-role");
        let launcher = HostLauncher::new()
            .data_dir(&root)
            .widevine_path(root.join("missing-cdm"));
        assert!(
            launcher
                .command(Path::new("spotcore-engine"), true, 1234)
                .is_err()
        );
        let command = launcher
            .browser_role(crate::BrowserRole::Services)
            .command(Path::new("spotcore-engine"), true, 1234)
            .unwrap();
        let arguments: Vec<_> = command.as_std().get_args().collect();
        assert!(arguments.contains(&std::ffi::OsStr::new("--services-only")));
        assert!(!arguments.contains(&std::ffi::OsStr::new("--widevine")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn chromium_drm_preparation_preserves_preferences_and_registers_component() {
        let root = scratch("chromium-drm");
        let component = root.join("component");
        let binary = component
            .join("_platform_specific")
            .join(widevine_platform())
            .join(WIDEVINE_LIB);
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(&binary, b"fixture").unwrap();
        std::fs::write(
            component.join("manifest.json"),
            br#"{"name":"WidevineCdm"}"#,
        )
        .unwrap();
        let profile = root.join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(
            profile.join("Local State"),
            br#"{"keep":7,"brave":{"other":true,"widevine_opted_in":false}}"#,
        )
        .unwrap();
        prepare_chromium_drm(&profile, Path::new("brave-browser"), Some(&binary)).unwrap();
        let state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(profile.join("Local State")).unwrap()).unwrap();
        assert_eq!(state["keep"], 7);
        assert_eq!(state["brave"]["other"], true);
        assert_eq!(state["brave"]["widevine_opted_in"], true);
        #[cfg(target_os = "linux")]
        {
            let hint: serde_json::Value = serde_json::from_slice(
                &std::fs::read(profile.join("WidevineCdm/latest-component-updated-widevine-cdm"))
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(
                hint["Path"],
                std::fs::canonicalize(component).unwrap().to_str().unwrap()
            );
        }
        std::fs::write(profile.join("Local State"), b"malformed").unwrap();
        assert!(prepare_chromium_drm(&profile, Path::new("brave-browser"), Some(&binary)).is_err());
        assert_eq!(
            std::fs::read(profile.join("Local State")).unwrap(),
            b"malformed"
        );
        let untouched = root.join("no-cdm");
        prepare_chromium_drm(&untouched, Path::new("brave-browser"), None).unwrap();
        let state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(untouched.join("Local State")).unwrap()).unwrap();
        assert_eq!(state["brave"]["widevine_opted_in"], true);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn failed_wrapper_startup_kills_its_remaining_children() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("wrapper-child");
        let script = root.join("wrapper");
        let pidfile = root.join("pid");
        std::fs::write(
            &script,
            format!("#!/bin/sh\nsleep 60 &\necho $! > '{}'\n", pidfile.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let result = HostLauncher::new()
            .data_dir(&root)
            .engine(BrowserEngine::Chromium)
            .host_path(script)
            .cdp_port(find_free_port().unwrap())
            .spawn()
            .await;
        assert!(result.is_err());
        let pid = std::fs::read_to_string(pidfile).unwrap();
        for _ in 0..20 {
            let state = std::fs::read_to_string(format!("/proc/{}/status", pid.trim()));
            if state.as_ref().map_or(true, |value| {
                value.lines().any(|line| {
                    line.starts_with("State:")
                        && (line.contains("Z (zombie)") || line.contains("X (dead)"))
                })
            }) {
                std::fs::remove_dir_all(root).unwrap();
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("wrapper child survived failed startup");
    }

    #[test]
    fn preferred_engine_round_trip_is_scoped_and_does_not_store_credentials() {
        let root = scratch("preferred-engine");
        let binary = root.join(if cfg!(windows) {
            "browser.exe"
        } else {
            "browser"
        });
        std::fs::write(&binary, "fixture").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let base = HostLauncher::new()
            .data_dir(&root)
            .session_cookie("never-persist-this");
        let mut candidate = base.browser_candidate(&root, BrowserCommand::direct(binary.clone()));
        candidate.helpers = true;
        base.remember_candidate(&candidate);
        let cached = base.cached_candidate().unwrap();
        assert!(cached.same_candidate(&candidate));
        assert_eq!(cached.profile_dir, candidate.profile_dir);
        let file = base.preference_file().unwrap();
        assert!(
            !std::fs::read_to_string(&file)
                .unwrap()
                .contains("never-persist-this")
        );
        assert!(
            base.clone()
                .browser_role(crate::BrowserRole::Services)
                .cached_candidate()
                .is_none()
        );
        assert!(
            base.clone()
                .engine(BrowserEngine::Chromium)
                .cached_candidate()
                .is_none()
        );
        // Updating the installation revalidates the same choice, without full discovery.
        std::fs::write(&binary, "updated fixture").unwrap();
        assert!(base.cached_candidate().unwrap().same_candidate(&candidate));
        std::fs::remove_file(&binary).unwrap();
        assert!(base.cached_candidate().is_none());
        std::fs::write(&file, "not JSON").unwrap();
        assert!(base.cached_candidate().is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sandboxed_browser_applications_have_separate_owned_profiles() {
        let root = scratch("wrapper-profiles");
        let base = HostLauncher::new().data_dir(&root);
        let first = base.browser_candidate(
            &root,
            BrowserCommand {
                executable: "/usr/bin/flatpak".into(),
                args: vec!["run".into(), "org.example.One".into()],
            },
        );
        let second = base.browser_candidate(
            &root,
            BrowserCommand {
                executable: "/usr/bin/flatpak".into(),
                args: vec!["run".into(), "org.example.Two".into()],
            },
        );
        assert_ne!(first.profile_dir, second.profile_dir);
        assert!(!first.same_candidate(&second));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn automatic_order_keeps_engine_options_and_explicit_selection() {
        let root = scratch("candidates");
        let launcher = HostLauncher::new()
            .data_dir(&root)
            .session_cookie("private-cookie")
            .headless(false)
            .no_cuts(true);
        let candidates = launcher.candidates().unwrap();
        assert_eq!(candidates.first().unwrap().engine, BrowserEngine::Qt);
        let system_index = if cfg!(target_os = "linux") { 2 } else { 1 };
        if cfg!(target_os = "linux") {
            assert_eq!(candidates[1].engine, BrowserEngine::Qt);
            assert!(!candidates[0].helpers && candidates[1].helpers);
        }
        assert_eq!(candidates[system_index].engine, BrowserEngine::System);
        assert!(
            candidates[system_index + 1..]
                .iter()
                .all(|c| c.engine == BrowserEngine::Chromium)
        );
        assert!(candidates.iter().all(|c| !c.headless
            && c.no_cuts
            && c.session_cookie.as_deref() == Some("private-cookie")));
        let pinned = launcher.host_path("chosen-host");
        assert!(!pinned.automatic());
        let modes = pinned.candidates().unwrap();
        assert_eq!(modes.len(), if cfg!(target_os = "linux") { 2 } else { 1 });
        assert!(
            modes
                .iter()
                .all(|mode| mode.host_path == pinned.host_path && mode.engine == pinned.engine)
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn chromium_keeps_memory_flags_and_cookie_out_of_arguments() {
        let root = scratch("chromium-flags");
        let launcher = HostLauncher::new()
            .data_dir(&root)
            .engine(BrowserEngine::Chromium)
            .session_cookie("private-cookie");
        let command = launcher
            .command(Path::new("chromium"), false, 9222)
            .unwrap();
        let args: Vec<_> = command.as_std().get_args().collect();
        for flag in [
            "--headless=new",
            "--enable-low-end-device-mode",
            "--disable-extensions",
            "--disable-background-networking",
        ] {
            assert!(args.contains(&std::ffi::OsStr::new(flag)));
        }
        assert!(
            !args
                .iter()
                .any(|arg| arg.to_string_lossy().starts_with("--mute-audio"))
        );
        assert!(!format!("{command:?}").contains("private-cookie"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn explicit_engine_preserves_executable_type() {
        let launcher = HostLauncher::new().host_path("chosen-host");
        assert!(
            launcher
                .clone()
                .engine(BrowserEngine::Qt)
                .resolve_host()
                .unwrap()
                .1
        );
        assert!(
            !launcher
                .engine(BrowserEngine::Chromium)
                .resolve_host()
                .unwrap()
                .1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn system_shutdown_allows_the_host_to_finish() {
        let child = tokio::process::Command::new("sleep")
            .arg("0.1")
            .spawn()
            .unwrap();
        let mut host = ManagedHost {
            child: Some(child),
            process_group: None,
            port: 0,
            cdp_url: String::new(),
            is_custom_engine: true,
            engine: BrowserEngine::System,
        };
        host.shutdown().await.unwrap();
        assert!(host.child.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_waits_for_the_owned_process_and_is_idempotent() {
        let child = tokio::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let mut host = super::ManagedHost {
            child: Some(child),
            process_group: None,
            port: 0,
            cdp_url: String::new(),
            is_custom_engine: true,
            engine: BrowserEngine::Qt,
        };
        host.shutdown().await.unwrap();
        assert!(host.child.is_none());
        host.shutdown().await.unwrap();
    }

    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("spotcore-host-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn widevine_scan_finds_bundled_cdm_without_version_directory() {
        let root = scratch("bundled-cdm");
        let platform = root
            .join("WidevineCdm/_platform_specific")
            .join(widevine_platform());
        std::fs::create_dir_all(&platform).unwrap();
        std::fs::write(platform.join(WIDEVINE_LIB), b"fake").unwrap();
        assert_eq!(
            find_widevine_in_profile(&root).unwrap(),
            platform.join(WIDEVINE_LIB)
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn custom_paths_preserve_spaces_and_unicode() {
        let root = scratch("app space 音楽");
        let profile = root.join("profile space 音楽");
        let launcher = HostLauncher::new().profile_dir(&profile).data_dir(&root);
        let command = launcher
            .command(Path::new("spotcore-engine"), true, 1234)
            .unwrap();
        let args: Vec<_> = command.as_std().get_args().collect();
        assert_eq!(args[0], "--parent-pid");
        assert_eq!(args[1], std::process::id().to_string().as_str());
        assert_eq!(args[2], "--backend");
        assert_eq!(args[3], "spotcore-engine");
        assert_eq!(args[4], "--");
        assert_eq!(args[5], "--profile-dir");
        assert_eq!(args[6], profile.as_os_str());
        assert_eq!(launcher.root().unwrap(), root);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn widevine_uses_newest_matching_architecture() {
        let root = scratch("versions");
        for (version, arch) in [
            ("4.9.9.0", widevine_platform()),
            ("4.10.1.0", widevine_platform()),
            ("99.0.0.0", "foreign_cpu".into()),
        ] {
            let dir = root
                .join("WidevineCdm")
                .join(version)
                .join("_platform_specific")
                .join(arch);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(WIDEVINE_LIB), b"fake").unwrap();
        }
        assert!(
            find_widevine_in_profile(&root)
                .unwrap()
                .components()
                .any(|part| part.as_os_str() == "4.10.1.0")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn profile_override_keeps_data_root_and_secrets_are_redacted() {
        let root = scratch("root");
        let launcher = HostLauncher::new()
            .data_dir(&root)
            .profile_dir(root.join("profiles/account"))
            .session_cookie("secret-cookie");
        assert_eq!(launcher.root().unwrap(), root);
        assert!(!format!("{launcher:?}").contains("secret-cookie"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn host_bin_names_carry_platform_suffix() {
        let names = host_bin_names();
        assert_eq!(names[0], format!("spotcore-qt-engine{EXE_SUFFIX}"));
        assert_eq!(names[1], format!("spotcore{EXE_SUFFIX}"));
        if cfg!(windows) {
            assert!(names.iter().all(|n| n.ends_with(".exe")));
        } else {
            assert!(names.iter().all(|n| !n.ends_with(".exe")));
        }
    }

    #[test]
    fn session_cookie_is_passed_in_the_environment_only() {
        let launcher = HostLauncher::new().session_cookie("AQDsecret");
        let cmd = launcher
            .command(Path::new("/tmp/spotcore-engine"), true, 1234)
            .unwrap();
        let cmd = cmd.as_std();
        assert_eq!(
            cmd.get_envs()
                .find(|(key, _)| *key == "SPOTCORE_SP_DC")
                .and_then(|(_, value)| value),
            Some(std::ffi::OsStr::new("AQDsecret"))
        );
        assert!(
            !cmd.get_args()
                .any(|arg| arg.to_string_lossy().contains("AQDsecret"))
        );

        let empty = HostLauncher::new().session_cookie("");
        let empty = empty
            .command(Path::new("/tmp/spotcore-engine"), true, 1234)
            .unwrap();
        assert!(
            empty
                .as_std()
                .get_envs()
                .all(|(key, _)| key != "SPOTCORE_SP_DC")
        );
    }

    #[test]
    fn default_profile_dir_is_under_spotcore() {
        let dir = default_profile_dir();
        assert!(
            dir.ends_with("spotcore/profile"),
            "unexpected path: {dir:?}"
        );
    }

    #[test]
    fn widevine_scan_walks_version_and_arch() {
        let root = scratch("widevine");
        let arch = root
            .join("WidevineCdm")
            .join("4.10.3112.0")
            .join("_platform_specific")
            .join(widevine_platform());
        std::fs::create_dir_all(&arch).unwrap();
        std::fs::write(arch.join(WIDEVINE_LIB), b"fake").unwrap();

        let found = find_widevine_in_profile(&root).expect("cdm should be found");
        assert_eq!(found.file_name().unwrap(), WIDEVINE_LIB);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    #[ignore = "requires Chromium in SPOTCORE_TEST_BROWSER and a built spotcore-engine launcher"]
    async fn managed_chromium_seeds_its_cookie_without_leaving_blank() {
        let binary = std::env::var_os("SPOTCORE_TEST_BROWSER").expect("Chromium path required");
        let root = scratch("deferred-live-chromium");
        let launcher = HostLauncher::new()
            .engine(BrowserEngine::Chromium)
            .host_path(PathBuf::from(binary))
            .data_dir(&root)
            .browser_role(crate::BrowserRole::Services)
            .defer_navigation(true)
            .session_cookie("isolated-fixture-cookie");
        let mut host = launcher.clone().spawn_configured().await.unwrap();
        launcher.seed_session(&host).await.unwrap();
        let cdp = crate::cdp::Cdp::connect(host.cdp_url(), None, true)
            .await
            .unwrap();
        let tree = cdp
            .request("Page.getFrameTree", serde_json::json!({}))
            .await
            .unwrap();
        let cookies = cdp
            .request(
                "Network.getCookies",
                serde_json::json!({"urls":["https://open.spotify.com/"]}),
            )
            .await
            .unwrap();
        cdp.close().await;
        host.shutdown().await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(tree["frameTree"]["frame"]["url"], "about:blank");
        assert!(
            cookies["cookies"]
                .as_array()
                .unwrap()
                .iter()
                .any(|cookie| cookie["name"] == "sp_dc"
                    && cookie["value"] == "isolated-fixture-cookie")
        );
    }

    #[tokio::test]
    #[ignore = "requires a locally built Qt helper in SPOTCORE_TEST_QT_ENGINE"]
    async fn branded_qt_helper_passes_identity_verification() {
        let binary = std::env::var_os("SPOTCORE_TEST_QT_ENGINE").expect("Qt helper path required");
        let root = scratch("branded-qt");
        std::fs::create_dir_all(&root).unwrap();
        let mut host = HostLauncher::new()
            .application_name("SpotDesk")
            .helper_names(spotcore_core::HelperNames::for_app("spotdesk").unwrap())
            .engine(BrowserEngine::Qt)
            .host_path(PathBuf::from(binary))
            .data_dir(&root)
            .profile_dir(root.join("profile"))
            .defer_navigation(true)
            .spawn_configured()
            .await
            .unwrap();
        assert_eq!(host.engine(), BrowserEngine::Qt);
        host.shutdown().await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn engine_identity_rejects_a_foreign_endpoint() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for (browser, accepted) in [("spotcore-engine/", true), ("Chrome/140.0.0.0", false)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let body = format!("{{\"Browser\":\"{browser}\"}}");
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 1024];
                let read = socket.read(&mut buf).await.expect("client sent a request");
                assert!(read > 0, "client sent an empty request");
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });

            let url = format!("http://{addr}/json/version");
            let client = reqwest::Client::new();
            let result = verify_engine_identity(&client, &url, "http://127.0.0.1:1").await;
            assert_eq!(result.is_ok(), accepted, "browser {browser:?}");
            server.await.unwrap();
        }
    }

    #[test]
    fn widevine_scan_returns_none_without_cdm() {
        let root = scratch("empty");
        assert!(find_widevine_in_profile(&root).is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
