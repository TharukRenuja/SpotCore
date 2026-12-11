//! Installed browser registrations. Entries supply executables, never shell commands.
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct BrowserCommand {
    pub executable: PathBuf,
    pub args: Vec<String>,
}

impl BrowserCommand {
    pub fn direct(executable: PathBuf) -> Self {
        Self {
            executable,
            args: Vec::new(),
        }
    }

    pub fn available(&self) -> bool {
        executable_file(&self.executable)
    }

    pub fn identity(&self) -> String {
        use sha1::{Digest, Sha1};
        let mut hash = Sha1::new();
        hash.update(self.executable.as_os_str().as_encoded_bytes());
        for argument in &self.args {
            hash.update([0]);
            hash.update(argument.as_bytes());
        }
        format!("{:x}", hash.finalize())
    }

    pub fn unsupported(&self) -> bool {
        let name = self
            .executable
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        let name = name.strip_suffix(".exe").unwrap_or(&name);
        let gecko_or_webkit = |name: &str| {
            [
                "firefox",
                "librewolf",
                "waterfox",
                "floorp",
                "safari",
                "falkon",
                "epiphany",
                "org.gnome.epiphany",
                "org.mozilla.firefox",
            ]
            .iter()
            .any(|family| name == *family || name.starts_with(&format!("{family}-")))
        };
        gecko_or_webkit(name)
            || self
                .args
                .last()
                .is_some_and(|name| gecko_or_webkit(&name.to_lowercase()))
    }
}

fn executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub(super) fn unique(commands: impl IntoIterator<Item = BrowserCommand>) -> Vec<BrowserCommand> {
    let mut seen = HashSet::new();
    commands
        .into_iter()
        .filter_map(|mut command| {
            if !command.available() {
                return None;
            }
            command.executable = std::path::absolute(&command.executable).ok()?;
            let canonical = std::fs::canonicalize(&command.executable)
                .unwrap_or_else(|_| command.executable.clone());
            let key = if canonical.file_stem().is_some_and(|name| name == "snap") {
                command.executable.clone()
            } else {
                canonical
            };
            seen.insert((key, command.args.clone())).then_some(command)
        })
        .collect()
}

#[cfg(any(test, target_os = "linux"))]
fn resolve(executable: &str, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let executable = Path::new(executable);
    if executable.is_absolute() {
        return executable_file(executable).then(|| executable.to_owned());
    }
    if executable.components().count() != 1 {
        return None;
    }
    std::env::split_paths(path?)
        .map(|dir| dir.join(executable))
        .find(|path| executable_file(path))
}

// Desktop Entry Exec quoting is not shell quoting; expansions and shell evaluation are forbidden.
#[cfg(any(test, target_os = "linux"))]
fn exec_words(command: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for character in command.chars() {
        if escaped {
            word.push(character);
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == '"' {
            quoted = !quoted;
        } else if character.is_whitespace() && !quoted {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
        } else {
            word.push(character);
        }
    }
    if quoted || escaped {
        return None;
    }
    if !word.is_empty() {
        words.push(word);
    }
    Some(words)
}

#[cfg(any(test, target_os = "linux"))]
fn desktop_command(text: &str, path: Option<&std::ffi::OsStr>) -> Option<BrowserCommand> {
    let mut section = false;
    let mut values = std::collections::HashMap::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            section = line == "[Desktop Entry]";
            continue;
        }
        if section
            && !line.starts_with('#')
            && let Some((key, value)) = line.split_once('=')
        {
            values.insert(key, value);
        }
    }
    if values.get("Type") != Some(&"Application")
        || values.get("Hidden") == Some(&"true")
        || values.get("Terminal") == Some(&"true")
    {
        return None;
    }
    let browser = values
        .get("Categories")
        .is_some_and(|value| value.split(';').any(|category| category == "WebBrowser"))
        || values.get("MimeType").is_some_and(|value| {
            value
                .split(';')
                .any(|mime| matches!(mime, "x-scheme-handler/http" | "x-scheme-handler/https"))
        });
    if !browser {
        return None;
    }
    if let Some(binary) = values.get("TryExec") {
        resolve(binary, path)?;
    }
    let mut words = exec_words(values.get("Exec")?)?;
    if words.first().is_some_and(|word| {
        Path::new(word)
            .file_name()
            .is_some_and(|name| name == "env")
    }) {
        words.remove(0);
        while words
            .first()
            .is_some_and(|word| word == "--" || word.contains('=') && !word.starts_with('-'))
        {
            words.remove(0);
        }
    }
    let executable = resolve(words.first()?, path)?;
    let binary = executable.file_name()?.to_str()?;
    let args = if binary == "flatpak" {
        if words.get(1).map(String::as_str) != Some("run") {
            return None;
        }
        let mut args = vec!["run".to_owned()];
        let mut app = false;
        for word in words.iter().skip(2) {
            if word.contains('%') {
                break;
            }
            if word == "--file-forwarding" {
                continue;
            }
            if word.starts_with("--branch=")
                || word.starts_with("--arch=")
                || word.starts_with("--command=")
            {
                args.push(word.clone());
            } else if !word.starts_with('-') && word.split('.').count() >= 3 {
                args.push(word.clone());
                app = true;
                break;
            } else {
                return None;
            }
        }
        if !app {
            return None;
        }
        args
    } else if binary == "snap" {
        if words.get(1).map(String::as_str) != Some("run") {
            return None;
        }
        let app = words.get(2)?;
        if app.starts_with('-') || app.contains('%') {
            return None;
        }
        vec!["run".into(), app.clone()]
    } else {
        if matches!(
            binary,
            "sh" | "bash" | "dash" | "zsh" | "python" | "python3" | "perl" | "ruby"
        ) {
            return None;
        }
        Vec::new()
    };
    Some(BrowserCommand { executable, args })
}

#[cfg(target_os = "linux")]
pub(super) fn installed() -> Vec<BrowserCommand> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut roots = Vec::new();
    if let Some(data) = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        roots.push(data);
    } else if let Some(home) = &home {
        roots.push(home.join(".local/share"));
    }
    roots.extend(
        std::env::split_paths(
            &std::env::var_os("XDG_DATA_DIRS")
                .unwrap_or_else(|| "/usr/local/share:/usr/share".into()),
        )
        .filter(|path| path.is_absolute()),
    );
    if let Some(home) = home {
        roots.push(home.join(".local/share/flatpak/exports/share"));
    }
    roots.extend([
        PathBuf::from("/var/lib/flatpak/exports/share"),
        PathBuf::from("/var/lib/snapd/desktop"),
    ]);
    desktop_entries(&roots, std::env::var_os("PATH").as_deref())
}

#[cfg(any(test, target_os = "linux"))]
fn desktop_entries(roots: &[PathBuf], path: Option<&std::ffi::OsStr>) -> Vec<BrowserCommand> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    for root in roots {
        let Ok(directory) = std::fs::read_dir(root.join("applications")) else {
            continue;
        };
        let mut files: Vec<_> = directory
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "desktop"))
            .collect();
        files.sort();
        for file in files {
            if !seen.insert(file.file_name().unwrap_or_default().to_owned()) {
                continue;
            }
            if std::fs::metadata(&file).is_ok_and(|metadata| metadata.len() <= 128 * 1024)
                && let Ok(text) = std::fs::read_to_string(file)
                && let Some(command) = desktop_command(&text, path)
            {
                entries.push(command);
            }
        }
    }
    unique(entries)
}

#[cfg(target_os = "windows")]
pub(super) fn installed() -> Vec<BrowserCommand> {
    // Registry APIs through the OS's .NET host preserve Unicode paths and both registry views.
    let script = r#"
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new()
$commands = @()
foreach ($hive in @([Microsoft.Win32.RegistryHive]::CurrentUser, [Microsoft.Win32.RegistryHive]::LocalMachine)) {
 foreach ($view in @([Microsoft.Win32.RegistryView]::Registry64, [Microsoft.Win32.RegistryView]::Registry32)) {
  $root = [Microsoft.Win32.RegistryKey]::OpenBaseKey($hive, $view)
  $browsers = $root.OpenSubKey('Software\Clients\StartMenuInternet')
  if ($browsers) { foreach ($name in ($browsers.GetSubKeyNames() | Sort-Object)) {
   $key = $browsers.OpenSubKey($name + '\shell\open\command')
   if ($key) { $commands += [string]$key.GetValue(''); $key.Dispose() }
  }; $browsers.Dispose() }; $root.Dispose()
 }
}
ConvertTo-Json -Compress -InputObject @($commands)
"#;
    use std::os::windows::process::CommandExt;
    let output = std::process::Command::new("powershell.exe")
        .creation_flags(0x08000000)
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    registry_commands(&output.stdout)
}

#[cfg(any(test, target_os = "windows"))]
fn registry_commands(bytes: &[u8]) -> Vec<BrowserCommand> {
    let Ok(commands) = serde_json::from_slice::<Vec<String>>(bytes) else {
        return Vec::new();
    };
    unique(commands.into_iter().filter_map(|command| {
        let command = command.trim();
        // Registered Windows commands use quoted executable paths; arguments are not forwarded.
        let executable = if let Some(command) = command.strip_prefix('"') {
            command.split_once('"')?.0
        } else {
            command.split_whitespace().next()?
        };
        Some(BrowserCommand::direct(PathBuf::from(executable)))
    }))
}

#[cfg(target_os = "macos")]
pub(super) fn installed() -> Vec<BrowserCommand> {
    let mut bundles = Vec::new();
    if let Ok(output) = std::process::Command::new("/usr/bin/mdfind")
        .arg("kMDItemContentType == 'com.apple.application-bundle'")
        .output()
        && output.status.success()
    {
        bundles.extend(
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(PathBuf::from),
        );
    }
    let mut roots = vec![
        PathBuf::from("/Applications"),
        PathBuf::from("/System/Applications"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home).join("Applications"));
    }
    for root in roots {
        if let Ok(directory) = std::fs::read_dir(root) {
            bundles.extend(directory.flatten().map(|entry| entry.path()));
        }
    }
    bundles.sort();
    bundles.dedup();
    let mut commands = Vec::new();
    for bundle in bundles
        .into_iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "app"))
    {
        let plist = bundle.join("Contents/Info.plist");
        if let Ok(output) = std::process::Command::new("/usr/bin/plutil")
            .args(["-convert", "json", "-o", "-", "--"])
            .arg(plist)
            .output()
            && output.status.success()
            && let Some(command) = bundle_command(&bundle, &output.stdout)
        {
            commands.push(command);
        }
    }
    unique(commands)
}

#[cfg(any(test, target_os = "macos"))]
fn bundle_command(bundle: &Path, bytes: &[u8]) -> Option<BrowserCommand> {
    let plist: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let browser = plist
        .get("CFBundleURLTypes")?
        .as_array()?
        .iter()
        .any(|entry| {
            entry
                .get("CFBundleURLSchemes")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|schemes| {
                    schemes
                        .iter()
                        .any(|scheme| matches!(scheme.as_str(), Some("http" | "https")))
                })
        });
    if !browser {
        return None;
    }
    let executable = Path::new(plist.get("CFBundleExecutable")?.as_str()?);
    if executable.components().count() != 1
        || !matches!(
            executable.components().next()?,
            std::path::Component::Normal(_)
        )
    {
        return None;
    }
    Some(BrowserCommand::direct(
        bundle.join("Contents/MacOS").join(executable),
    ))
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
pub(super) fn installed() -> Vec<BrowserCommand> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("spotcore-discovery-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn executable(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "fixture").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    #[test]
    fn desktop_registration_finds_unknown_browser_without_forwarding_personal_profile_flags() {
        let root = root();
        let browser = root.join("New Browser");
        executable(&browser);
        let text = format!(
            "[Desktop Entry]\nType=Application\nMimeType=x-scheme-handler/https;\nExec=\"{}\" --user-data-dir=personal %U\n[Desktop Action New]\nExec=bad",
            browser.to_string_lossy().replace('\\', "\\\\")
        );
        let command = desktop_command(&text, None).unwrap();
        assert_eq!(command, BrowserCommand::direct(browser));
        assert!(
            desktop_command(
                &text.replace("Type=Application", "Type=Application\nHidden=true"),
                None
            )
            .is_none()
        );
        assert!(
            desktop_command(&text.replace("x-scheme-handler/https", "image/png"), None).is_none()
        );
        assert!(exec_words("\"unterminated").is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn desktop_entry_precedence_hides_system_registration_and_deduplicates_aliases() {
        let root = root();
        let user = root.join("user");
        let system = root.join("system");
        for directory in [&user, &system] {
            std::fs::create_dir_all(directory.join("applications")).unwrap();
        }
        let browser = root.join("helium");
        executable(&browser);
        let text = format!(
            "[Desktop Entry]\nType=Application\nCategories=Network;WebBrowser;\nExec=\"{}\" %U",
            browser.to_string_lossy().replace('\\', "\\\\")
        );
        std::fs::write(
            user.join("applications/browser.desktop"),
            "[Desktop Entry]\nHidden=true",
        )
        .unwrap();
        std::fs::write(system.join("applications/browser.desktop"), &text).unwrap();
        assert!(desktop_entries(&[user.clone(), system.clone()], None).is_empty());
        std::fs::write(user.join("applications/helium.desktop"), &text).unwrap();
        std::fs::write(system.join("applications/other.desktop"), &text).unwrap();
        assert_eq!(desktop_entries(&[user, system], None).len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wrapper_launch_keeps_only_application_identity_and_rejects_shell_commands() {
        let root = root();
        executable(&root.join("flatpak"));
        executable(&root.join("sh"));
        let path = std::env::join_paths([&root]).unwrap();
        let entry = "[Desktop Entry]\nType=Application\nCategories=WebBrowser;\nExec=env IGNORE=1 flatpak run --branch=stable --arch=x86_64 --command=browser --file-forwarding org.example.Browser @@u %U @@";
        let command = desktop_command(entry, Some(&path)).unwrap();
        assert_eq!(
            command.args,
            [
                "run",
                "--branch=stable",
                "--arch=x86_64",
                "--command=browser",
                "org.example.Browser"
            ]
        );
        assert!(
            desktop_command(
                &entry.replace("env IGNORE=1 flatpak run", "sh -c"),
                Some(&path)
            )
            .is_none()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn windows_registry_and_mac_bundle_metadata_resolve_unicode_paths() {
        let root = root();
        let binary = root.join("Browser λ").join("browser.exe");
        executable(&binary);
        let commands = serde_json::to_vec(&vec![format!(
            "\"{}\" --new-window \"%1\"",
            binary.display()
        )])
        .unwrap();
        assert_eq!(
            registry_commands(&commands),
            vec![BrowserCommand::direct(
                std::path::absolute(&binary).unwrap()
            )]
        );
        let bundle = root.join("New Browser.app");
        let metadata = serde_json::json!({"CFBundleExecutable":"Browser","CFBundleURLTypes":[{"CFBundleURLSchemes":["http","https"]}]});
        assert_eq!(
            bundle_command(&bundle, &serde_json::to_vec(&metadata).unwrap())
                .unwrap()
                .executable,
            bundle.join("Contents/MacOS/Browser")
        );
        let unsafe_metadata = serde_json::json!({"CFBundleExecutable":"../outside","CFBundleURLTypes":[{"CFBundleURLSchemes":["https"]}]});
        assert!(bundle_command(&bundle, &serde_json::to_vec(&unsafe_metadata).unwrap()).is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn known_non_cdp_families_are_not_launched_with_chromium_profile_flags() {
        for executable in [
            "firefox",
            "firefox.exe",
            "falkon",
            "Safari",
            "org.mozilla.firefox",
        ] {
            assert!(
                BrowserCommand::direct(executable.into()).unsupported(),
                "{executable}"
            );
        }
        for executable in ["helium", "vivaldi-stable", "Unknown Browser"] {
            assert!(!BrowserCommand::direct(executable.into()).unsupported());
        }
    }
}
