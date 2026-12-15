use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use notifier::app::{App, Options};
use notifier::db::Store;
use notifier::{log, service, util};

const HELP: &str = "\
notifier: comments for a Markdown site, by Webmention

Usage:
  notifier [--data DIR] [--listen ADDRESS]
      Run the notifier. On the first start it prints a setup code: open
      /notifier/setup in a browser and enter it to choose a password.
  notifier reset-password [--data DIR]
      Forget the password and print a new setup code.
  sudo notifier install-service --user NAME [--data DIR] [--listen ADDRESS]
      Install a system service that starts the notifier with the machine
      and runs it as NAME.

Options:
  --data DIR          Where the notifier keeps its database
                      (default: ~/.local/share/notifier, or /var/lib/notifier
                      for install-service)
  --listen ADDRESS    Address and port to listen on (default: 127.0.0.1:8790)
  --allow-private     Read and send to addresses on private networks (only for
                      trying it out on one machine)
  --version           Print the version
";

struct Args {
    command: String,
    data: Option<PathBuf>,
    listen: SocketAddr,
    allow_private: bool,
    user: Option<String>,
}

fn parse() -> Result<Args, String> {
    let mut args = Args {
        command: "run".into(),
        data: None,
        listen: SocketAddr::from(([127, 0, 0, 1], 8790)),
        allow_private: false,
        user: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--data" => args.data = Some(it.next().ok_or("--data needs a folder")?.into()),
            "--listen" => {
                let value = it.next().ok_or("--listen needs an address")?;
                args.listen = value.parse().map_err(|_| {
                    format!("{value} isn't an address and port, like 127.0.0.1:8790")
                })?;
            }
            "--user" => args.user = Some(it.next().ok_or("--user needs a name")?),
            "--allow-private" => args.allow_private = true,
            "--version" | "-V" => args.command = "version".into(),
            "--help" | "-h" | "help" => args.command = "help".into(),
            "reset-password" | "install-service" if args.command == "run" => args.command = arg,
            other => return Err(format!("Unknown argument: {other}")),
        }
    }
    Ok(args)
}

fn default_data() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("notifier")
}

fn main() -> ExitCode {
    let args = match parse() {
        Ok(args) => args,
        Err(e) => {
            eprintln!("{e}\n\n{HELP}");
            return ExitCode::from(2);
        }
    };
    let result = match args.command.as_str() {
        "help" => {
            print!("{HELP}");
            Ok(())
        }
        "version" => {
            println!("notifier {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "reset-password" => reset_password(args.data.unwrap_or_else(default_data)),
        "install-service" => install_service(args),
        _ => run(args),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("notifier: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn reset_password(data: PathBuf) -> anyhow::Result<()> {
    let store = Store::open(&data.join("notifier.db"))?;
    let mut settings = store.settings()?;
    let code = util::setup_code();
    settings.password = None;
    settings.setup_code = Some(code.clone());
    store.save_settings(&settings)?;
    store.end_all_sessions()?;
    std::fs::write(data.join("setup-code.txt"), format!("{code}\n"))?;
    println!("The password is forgotten. Open /notifier/setup and enter the setup code {code}");
    Ok(())
}

fn install_service(args: Args) -> anyhow::Result<()> {
    let user = args
        .user
        .ok_or_else(|| anyhow::anyhow!("Say which user runs it: install-service --user NAME"))?;
    if user.is_empty()
        || user == "root"
        || !user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    {
        anyhow::bail!("{user} isn't a user name the notifier can run as (and not root).");
    }
    let data = args
        .data
        .unwrap_or_else(|| PathBuf::from("/var/lib/notifier"));
    std::fs::create_dir_all(&data)?;
    let status = std::process::Command::new("chown")
        .arg(format!("{user}:"))
        .arg(&data)
        .status()?;
    if !status.success() {
        anyhow::bail!("Couldn't give {} to {user}.", data.display());
    }
    let opts = Options {
        data,
        listen: args.listen,
        allow_private: false,
        scan_every: Duration::from_secs(15),
    };
    for line in service::install_system(&opts, &user)? {
        println!("{line}");
    }
    println!("See its setup code with: journalctl -u {}", service::UNIT);
    Ok(())
}

#[tokio::main]
async fn run(args: Args) -> anyhow::Result<()> {
    notifier::init_tls();
    let listener = tokio::net::TcpListener::bind(args.listen)
        .await
        .map_err(|e| anyhow::anyhow!("Couldn't listen on {}: {e}", args.listen))?;
    let opts = Options {
        data: args.data.unwrap_or_else(default_data),
        listen: listener.local_addr()?,
        allow_private: args.allow_private,
        scan_every: Duration::from_secs(15),
    };
    let app = App::open(opts)?;
    log::info(&format!(
        "Notifier {} listening on http://{}/notifier, data in {}",
        env!("CARGO_PKG_VERSION"),
        app.opts.listen,
        app.opts.data.display()
    ));
    notifier::spawn_workers(&app);
    notifier::serve(app, listener, stop()).await?;
    log::info("Stopped.");
    Ok(())
}

async fn stop() {
    let interrupt = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut terminate =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(signal) => signal,
                Err(_) => {
                    let _ = interrupt.await;
                    return;
                }
            };
        tokio::select! {
            _ = interrupt => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = interrupt.await;
    }
}
