//! A profile is literal input. Only documented tool paths and DISPLAY may
//! override the inherited environment. In particular, never inherit wipe consent.
use crate::adb::native_path;
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

pub type Values = BTreeMap<String, String>;

fn parse(source: &str) -> Result<Values> {
    let mut values = Values::new();
    for (i, line) in source.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let number = i + 1;
        let (key, value) = line
            .split_once('=')
            .with_context(|| format!("invalid profile line {number}"))?;
        ensure!(
            !key.is_empty()
                && key.bytes().enumerate().all(|(i, c)| c == b'_'
                    || c.is_ascii_alphabetic()
                    || (i > 0 && c.is_ascii_digit())),
            "invalid profile line {number}"
        );
        ensure!(
            !value.contains(['$', '`', '\0', '\r']),
            "shell expansion is not allowed at profile line {number}"
        );
        let value = value.trim();
        let value = if value.starts_with(['"', '\'']) {
            ensure!(
                value.len() >= 2 && value.as_bytes().last() == value.as_bytes().first(),
                "unmatched profile quotes at line {number}"
            );
            &value[1..value.len() - 1]
        } else {
            value
        };
        values.insert(key.into(), value.into());
    }
    Ok(values)
}

fn env_path(key: &str) -> Result<Option<PathBuf>> {
    env::var(key)
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| native_path(&s))
        .transpose()
}

fn home() -> Result<PathBuf> {
    env_path("HOME")?
        .or_else(env::home_dir)
        .context("Home directory not found")
}

pub fn load(arg: Option<String>) -> Result<Values> {
    let path = if let Some(path) = arg.filter(|s| !s.is_empty()) {
        native_path(&path)?
    } else if let Some(path) = env_path("ANDROID_PROFILE")? {
        path
    } else {
        env_path("ANDROID_PROFILE_DIR")?
            .unwrap_or(home()?.join("android-profiles"))
            .join("mobile.profile")
    };
    let values = parse(
        &fs::read_to_string(&path)
            .with_context(|| format!("Cannot read profile {}", path.display()))?,
    )?;
    for key in [
        "ARCH",
        "ABI",
        "AVD_ARCH",
        "AVD_ABI",
        "AVDMANAGER_ABI",
        "AVDMANAGER_ARCH",
        "EMULATOR_ABI",
        "EMULATOR_ARCH",
    ] {
        ensure!(
            !values.contains_key(key),
            "profile must not define architecture ({key}); architecture is detected dynamically"
        );
    }
    ensure!(
        values.get("AVD_NAME").is_some_and(|s| !s.is_empty()),
        "required profile key AVD_NAME is missing or empty"
    );
    ensure!(
        !values["AVD_NAME"].contains(['/', '\\'])
            && !matches!(values["AVD_NAME"].as_str(), "." | ".."),
        "invalid AVD name"
    );
    Ok(values)
}

pub fn enabled(value: &str) -> bool {
    matches!(value, "true" | "TRUE" | "yes" | "YES" | "1" | "on" | "ON")
}

pub fn arguments(values: &Values, prefix: &str, dash: &str, excludes: &[&str]) -> Vec<String> {
    let mut args = vec![];
    for kind in ["FLAG", "VALUE"] {
        let marker = format!("{prefix}_{kind}_");
        for (key, value) in values {
            let Some(name) = key.strip_prefix(&marker) else {
                continue;
            };
            if excludes.contains(&name) || value.is_empty() || (kind == "FLAG" && !enabled(value)) {
                continue;
            }
            args.push(format!("{dash}{}", name.replace('_', "-")));
            if kind == "VALUE" {
                args.push(value.clone());
            }
        }
    }
    args
}

pub fn resolve_in(dir: &Path, name: &str) -> Option<PathBuf> {
    ["", ".bat", ".cmd", ".exe"]
        .into_iter()
        .map(|ext| dir.join(format!("{name}{ext}")))
        .find(|p| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if !p
                    .metadata()
                    .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
                {
                    return false;
                }
            }
            p.is_file()
        })
}

pub fn on_path(name: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?).find_map(|dir| resolve_in(&dir, name))
}

#[cfg(any(windows, test))]
fn validate_batch(arg: &str) -> Result<()> {
    ensure!(
        !arg.contains(['\r', '\n', '"', '%', '!', '^', '&', '|', '<', '>']) && !arg.ends_with('\\'),
        "Unsupported metacharacter or trailing backslash in Windows batch tool argument"
    );
    Ok(())
}

pub fn command(path: &Path, args: &[String]) -> Result<Command> {
    #[cfg(windows)]
    {
        let suffix = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(suffix.as_str(), "bat" | "cmd") {
            validate_batch(path.to_str().context("Invalid batch path")?)?;
            for arg in args {
                validate_batch(arg)?;
            }
        } else if !matches!(suffix.as_str(), "exe" | "com") {
            use std::io::Read;
            let mut magic = [0; 2];
            if fs::File::open(path)?.read_exact(&mut magic).is_ok() && magic == *b"#!" {
                // A bare bash.exe can resolve to the WSL launcher before Git's PATH entry.
                let mut cmd = Command::new(native_path("/usr/bin/bash.exe")?);
                cmd.args(["-c", r#"exec "$@""#, "android-tool"])
                    .arg(path)
                    .args(args);
                return Ok(cmd);
            }
        }
    }
    let mut cmd = Command::new(path);
    cmd.args(args);
    Ok(cmd)
}

pub struct Tools {
    pub sdk: PathBuf,
    paths: BTreeMap<&'static str, PathBuf>,
}

impl Tools {
    pub fn use_sdk_home(&mut self) {
        self.paths.insert("ANDROID_HOME", self.sdk.clone());
    }
    pub fn new(values: &Values) -> Result<Self> {
        let mut paths = BTreeMap::new();
        for key in ["ANDROID_HOME", "ANDROID_AVD_HOME", "ANDROID_USER_HOME"] {
            if let Some(value) = values.get(key).cloned().or_else(|| env::var(key).ok()) {
                paths.insert(key, native_path(&value)?);
            }
        }
        let sdk = paths
            .get("ANDROID_HOME")
            .filter(|p| !p.as_os_str().is_empty())
            .cloned()
            .unwrap_or(home()?.join("android-sdk"));
        Ok(Self { sdk, paths })
    }

    pub fn avds(&self) -> Result<PathBuf> {
        let path = |key: &str| {
            self.paths
                .get(key)
                .filter(|p| !p.as_os_str().is_empty())
                .cloned()
        };
        if let Some(avds) = path("ANDROID_AVD_HOME") {
            return Ok(avds);
        }
        Ok(path("ANDROID_USER_HOME")
            .unwrap_or(home()?.join(".android"))
            .join("avd"))
    }

    pub fn config(&self, values: &Values) -> Result<PathBuf> {
        if let Some(dir) = values
            .get("AVDMANAGER_VALUE_path")
            .filter(|s| !s.is_empty())
        {
            return Ok(native_path(dir)?.join("config.ini"));
        }
        let avds = self.avds()?;
        let name = &values["AVD_NAME"];
        let descriptor = avds.join(format!("{name}.ini"));
        let dir = if descriptor.try_exists()? {
            let values = read_ini(&descriptor)?;
            values
                .get("path")
                .filter(|v| !v.is_empty())
                .map(|s| native_path(s))
                .transpose()?
        } else {
            None
        };
        Ok(dir
            .unwrap_or_else(|| avds.join(format!("{name}.avd")))
            .join("config.ini"))
    }

    pub fn run(&self, name: &str, args: &[String]) -> Result<Command> {
        let dir = match name {
            "emulator" => "emulator",
            "avdmanager" | "sdkmanager" => "cmdline-tools/latest/bin",
            _ => bail!("Unknown Android tool"),
        };
        let path = on_path(name)
            .or_else(|| resolve_in(&self.sdk.join(dir), name))
            .with_context(|| {
                format!("Android tool not found: {name}. Add it to PATH or set ANDROID_HOME.")
            })?;
        let mut cmd = command(&path, args)?;
        cmd.envs(&self.paths);
        Ok(cmd)
    }
}

pub fn read_ini(path: &Path) -> Result<Values> {
    let mut values = Values::new();
    let data = fs::read_to_string(path)?;
    for line in data.trim_start_matches('\u{feff}').lines().map(str::trim) {
        if !line.starts_with(['#', ';'])
            && let Some((key, value)) = line.split_once('=')
        {
            values
                .entry(key.trim().into())
                .or_insert_with(|| value.trim().into());
        }
    }
    Ok(values)
}

pub fn apply_config(path: &Path, values: &Values) -> Result<()> {
    use std::io::Write;
    let overrides: Values = values
        .iter()
        .filter_map(|(key, v)| {
            key.strip_prefix("EMULATOR_CONFIG_")
                .map(|name| (name.replace("__", "."), v.clone()))
        })
        .collect();
    if overrides.is_empty() {
        return Ok(());
    }
    let mut pending = overrides.clone();
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().context("Missing AVD directory")?)?;
    let data = fs::read_to_string(path)?;
    for line in data.trim_start_matches('\u{feff}').lines() {
        if let Some((k, _)) = line.split_once('=')
            && overrides.contains_key(k.trim())
        {
            let key = k.trim();
            if let Some(value) = pending.remove(key) {
                writeln!(tmp, "{key}={value}")?;
            }
        } else {
            writeln!(tmp, "{line}")?;
        }
    }
    for (key, value) in pending {
        writeln!(tmp, "{key}={value}")?;
    }
    tmp.as_file()
        .set_permissions(fs::metadata(path)?.permissions())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn profiles_are_literal_case_sensitive_utf8_with_crlf() {
        let values =
            parse("# comment\r\nAVD_NAME='with spaces'\r\nTEST=value; touch ignored\r\n").unwrap();
        assert_eq!(values["AVD_NAME"], "with spaces");
        assert_eq!(values["TEST"], "value; touch ignored");
        for value in [
            "$(touch ignored)",
            "$HOME",
            "`touch ignored`",
            "\"unmatched",
            "\0",
        ] {
            assert!(parse(&format!("KEY={value}")).is_err());
        }
        for line in [
            "1KEY=value",
            "foo-bar=value",
            "=value",
            "NAME =test",
            "source other",
        ] {
            assert!(parse(line).is_err());
        }
    }

    #[test]
    fn batch_arguments_reject_metacharacters_and_trailing_backslashes() {
        for bad in [
            "C:\\data\\",
            "%PATH%",
            "!x!",
            "a&b",
            "a|b",
            "a\nb",
            "a^b",
            "a>b",
            "a<b",
            "a\"b",
        ] {
            assert!(validate_batch(bad).is_err());
        }
        assert!(validate_batch("space 名称").is_ok());
    }

    #[test]
    fn script_shebang_preserves_literal_and_empty_arguments() {
        let dir = tempfile::Builder::new()
            .prefix("tool fixture ")
            .tempdir()
            .unwrap();
        let path = dir.path().join("tool");
        fs::write(
            &path,
            r#"#!/usr/bin/env bash
[[ $# == 2 && "$1" == 'space $value' && -z "$2" ]] || exit 1
exit 17
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut cmd = command(&path, &["space $value".into(), "".into()]).unwrap();
        #[cfg(windows)]
        assert!(Path::new(cmd.get_program()).is_absolute());
        let status = cmd.status().unwrap();
        assert_eq!(status.code(), Some(17));
    }
}
