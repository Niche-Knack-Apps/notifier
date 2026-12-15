//! Starting automatically when the machine starts, with systemd: a user service (no root needed; it
//! keeps running after sign-out once "lingering" is on), or a system service installed as root.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::app::Options;

pub const UNIT: &str = "notifier.service";

/// What is in place now.
#[derive(Debug, Default)]
pub struct Status {
    /// systemd runs this machine.
    pub systemd: bool,
    /// This process was started by systemd.
    pub running_as_service: bool,
    /// A user service is installed and enabled.
    pub user_enabled: bool,
    /// A system service is installed.
    pub system_installed: bool,
    /// The user's services run without anyone signed in.
    pub lingering: bool,
    pub user: String,
}

pub fn user_name() -> String {
    std::env::var("USER")
        .ok()
        .filter(|u| !u.is_empty())
        .or_else(|| run("id", &["-un"]).ok().map(|s| s.trim().to_string()))
        .unwrap_or_default()
}

pub fn status() -> Status {
    let user = user_name();
    Status {
        systemd: Path::new("/run/systemd/system").is_dir(),
        running_as_service: std::env::var_os("INVOCATION_ID").is_some(),
        user_enabled: run("systemctl", &["--user", "is-enabled", UNIT])
            .is_ok_and(|s| s.trim() == "enabled"),
        system_installed: Path::new("/etc/systemd/system").join(UNIT).is_file(),
        lingering: !user.is_empty() && Path::new("/var/lib/systemd/linger").join(&user).exists(),
        user,
    }
}

fn quote(arg: &str) -> String {
    format!("\"{}\"", arg.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The unit file. `user` is set for a system service.
pub fn unit(exe: &Path, opts: &Options, user: Option<&str>) -> String {
    let mut text = String::from(
        "[Unit]\nDescription=Notifier: comments for a Markdown site\nAfter=network-online.target\nWants=network-online.target\n\n[Service]\n",
    );
    text.push_str(&format!(
        "ExecStart={} --data {} --listen {}\n",
        quote(&exe.to_string_lossy()),
        quote(&opts.data.to_string_lossy()),
        opts.listen
    ));
    if let Some(user) = user {
        text.push_str(&format!("User={user}\n"));
    }
    text.push_str("Restart=on-failure\nRestartSec=3\nNoNewPrivileges=yes\n\n[Install]\n");
    text.push_str(if user.is_some() {
        "WantedBy=multi-user.target\n"
    } else {
        "WantedBy=default.target\n"
    });
    text
}

fn user_unit_path() -> anyhow::Result<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .ok_or_else(|| anyhow::anyhow!("HOME isn't set"))?;
    Ok(config.join("systemd/user").join(UNIT))
}

/// Installs and enables a user service. Returns what was done, line by line.
pub fn install_user(opts: &Options) -> anyhow::Result<Vec<String>> {
    let exe = std::env::current_exe()?;
    let path = user_unit_path()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, unit(&exe, opts, None))?;
    let mut done = vec![format!("Wrote {}.", path.display())];
    run("systemctl", &["--user", "daemon-reload"])?;
    run("systemctl", &["--user", "enable", UNIT])?;
    done.push("Turned it on for the next start of this machine.".into());
    let user = user_name();
    if !Path::new("/var/lib/systemd/linger").join(&user).exists() {
        match run("loginctl", &["enable-linger", &user]) {
            Ok(_) => done.push("Let it run without anyone signed in.".into()),
            Err(_) => done.push(format!(
                "It will start only once {user} signs in. To start it at boot, an administrator can run: sudo loginctl enable-linger {user}"
            )),
        }
    }
    Ok(done)
}

/// Disables and removes the user service.
pub fn remove_user() -> anyhow::Result<Vec<String>> {
    let path = user_unit_path()?;
    let _ = run("systemctl", &["--user", "disable", UNIT]);
    if path.is_file() {
        std::fs::remove_file(&path)?;
    }
    let _ = run("systemctl", &["--user", "daemon-reload"]);
    Ok(vec!["It no longer starts by itself.".into()])
}

/// Installs, enables and starts a system service that runs as `user` (run as root).
pub fn install_system(opts: &Options, user: &str) -> anyhow::Result<Vec<String>> {
    let exe = std::env::current_exe()?;
    let path = Path::new("/etc/systemd/system").join(UNIT);
    std::fs::write(&path, unit(&exe, opts, Some(user)))?;
    run("systemctl", &["daemon-reload"])?;
    run("systemctl", &["enable", "--now", UNIT])?;
    Ok(vec![
        format!("Wrote {}.", path.display()),
        format!("It starts with this machine and runs as {user}."),
    ])
}

/// Starts the user service in place of this process.
pub fn hand_over() {
    let _ = Command::new("systemctl")
        .args(["--user", "start", UNIT])
        .spawn();
}

fn run(program: &str, args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new(program).args(args).output()?;
    if !output.status.success() {
        anyhow::bail!(
            "{program} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_unit_quotes_paths_and_names_the_user_for_a_system_service() {
        let opts = Options {
            data: PathBuf::from("/home/ann/notifier data"),
            listen: "127.0.0.1:8790".parse().expect("addr"),
            allow_private: false,
            scan_every: Duration::from_secs(15),
        };
        let text = unit(Path::new("/usr/local/bin/notifier"), &opts, Some("ann"));
        assert!(text.contains("ExecStart=\"/usr/local/bin/notifier\" --data \"/home/ann/notifier data\" --listen 127.0.0.1:8790\n"));
        assert!(text.contains("User=ann\n") && text.contains("WantedBy=multi-user.target"));
        assert!(unit(Path::new("/x"), &opts, None).contains("WantedBy=default.target"));
    }
}
