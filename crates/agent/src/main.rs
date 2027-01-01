use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(target_os = "linux")]
use anyhow::bail;
use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use cleandesk_agent::Config;
use cleandesk_agent::desktop::{Answer, Backend, Caller, OwnPhone};
use cleandesk_proto::{AGENT_PORT, Access, Secret, net};
use tokio::net::TcpListener;
use tracing::{info, warn};

/// Lets this computer be controlled through CleanDesk.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Configuration file [default: cleandesk/agent.json in the user configuration directory]
    #[arg(long, env = "CLEANDESK_AGENT_CONFIG", global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Add this computer to the directory
    Enroll {
        /// Server name or address, with an optional port
        #[arg(long)]
        server: String,
        /// Code from `cleandesk-server enroll-code`
        #[arg(long)]
        code: String,
        /// Name to show in the directory [default: host name]
        #[arg(long)]
        name: Option<String>,
        /// Allow connections without someone here approving each one
        #[arg(long)]
        unattended: bool,
    },
    /// Do everything a newly installed computer needs: approve screen sharing, add it to the directory, and
    /// start the agent now and at every login. Can be repeated
    #[cfg(target_os = "linux")]
    Setup {
        /// Server name or address, with an optional port. Not needed if the computer is in the directory already
        #[arg(long, requires = "code")]
        server: Option<String>,
        /// Code from `cleandesk-server enroll-code`
        #[arg(long, requires = "server")]
        code: Option<String>,
        /// Name to show in the directory [default: host name]
        #[arg(long, requires = "code")]
        name: Option<String>,
        /// Allow connections without someone here approving each one
        #[arg(long, requires = "code")]
        unattended: bool,
    },
    /// Approve screen sharing in the desktop's own dialog now, so it does not appear later
    Authorize,
    /// Start the agent again after someone has quit it, if this computer is set up to be controlled
    Start,
    /// Run the agent
    Run {
        /// Address to accept sessions on [default: this computer's Tailscale address]
        #[arg(long, env = "CLEANDESK_BIND")]
        bind: Option<IpAddr>,
        #[arg(long, default_value_t = AGENT_PORT)]
        port: u16,
        /// Share a generated picture instead of the real screen
        #[arg(long)]
        test_pattern: bool,
        /// Write the log to a file instead of the terminal
        #[arg(long)]
        log_file: Option<PathBuf>,
    },
    /// Print the licences of everything that is built into CleanDesk
    Licences,
    /// Run the agent as a service from now on. Needs an administrator
    #[cfg(windows)]
    Install,
    /// Stop and remove the service. Needs an administrator
    #[cfg(windows)]
    Uninstall,
    /// Used by the service manager
    #[cfg(windows)]
    #[command(hide = true)]
    Service,
    /// Used by the agent, to reach the signed-in user's clipboard
    #[cfg(windows)]
    #[command(hide = true)]
    Clipboard,
    /// Used by the agent, to reach files as the signed-in user
    #[cfg(windows)]
    #[command(hide = true)]
    Files,
    /// Used by the agent, to show the chat to whoever is at the computer
    #[command(hide = true)]
    Chat,
    /// Used by the version before when it updates itself, to print what the app has to tell macOS
    #[cfg(target_os = "macos")]
    #[command(hide = true)]
    InfoPlist,
    /// Used by the agent, to talk to whoever is at the computer
    #[command(hide = true)]
    Call,
}

fn main() -> Result<()> {
    cleandesk_agent::update::enable();
    let mut args: Vec<_> = std::env::args_os().collect();
    if cfg!(target_os = "macos") && args.len() == 1 {
        // Someone has opened the app, or typed `cleandesk`.
        args.push("start".into());
    }
    let cli = Cli::parse_from(args);
    match &cli.command {
        Command::Start => {
            ensure!(cleandesk_service::start()?, "this computer is not set up to be controlled");
            println!("The CleanDesk agent is running.");
            return Ok(());
        }
        Command::Licences => {
            std::io::stdout().write_all(include_bytes!("../../../THIRD-PARTY-LICENCES.txt"))?;
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        Command::InfoPlist => {
            print!("{}", include_str!("../../../packaging/macos/Info.plist"));
            return Ok(());
        }
        #[cfg(windows)]
        Command::Install => {
            cleandesk_agent::service::install()?;
            println!("The CleanDesk agent is running and will start with Windows.");
            return Ok(());
        }
        #[cfg(windows)]
        Command::Uninstall => return cleandesk_agent::service::uninstall(),
        #[cfg(windows)]
        Command::Service => {
            // The agent that it starts has a log of its own. This one works without, if it has to.
            let log = cleandesk_agent::data_dir().and_then(|dir| Ok(open_log(&dir.join("service.log"))?));
            if let Ok(log) = log {
                log_to(log);
            }
            return cleandesk_agent::service::run();
        }
        // Their output goes to the agent, so nothing may be logged there.
        #[cfg(windows)]
        Command::Clipboard | Command::Files => {}
        Command::Chat | Command::Call => {}
        Command::Run { log_file: Some(path), .. } => {
            let log = open_log(path).with_context(|| format!("opening {}", path.display()))?;
            log_to(log);
        }
        _ => tracing_subscriber::fmt().init(),
    }
    let runtime = tokio::runtime::Runtime::new()?;
    if matches!(cli.command, Command::Chat) {
        // On the main thread, where a Mac wants its windows.
        cleandesk_agent::chat::window::run(&runtime)?;
    }
    if matches!(cli.command, Command::Call) {
        cleandesk_agent::call::window::run(&runtime)?;
    }
    #[cfg(target_os = "macos")]
    if matches!(cli.command, Command::Run { test_pattern: false, .. }) {
        runtime.spawn(async {
            if let Err(e) = run(cli).await {
                tracing::error!("{e:#}");
            }
            std::process::exit(1);
        });
        cleandesk_agent::desktop::native::request_permissions();
        cleandesk_agent::desktop::native::run_main_loop();
        return Ok(());
    }
    runtime.block_on(run(cli))
}

fn log_to(file: std::fs::File) {
    tracing_subscriber::fmt().with_ansi(false).with_writer(std::sync::Mutex::new(file)).init();
}

/// Appends, but starts over once the file is large.
fn open_log(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let large = std::fs::metadata(path).is_ok_and(|file| file.len() > 5_000_000);
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true);
    if large {
        options.truncate(true)
    } else {
        options.append(true)
    };
    options.open(path)
}

async fn run(cli: Cli) -> Result<()> {
    let path = match cli.config {
        Some(path) => path,
        None => Config::default_path()?,
    };

    match cli.command {
        #[cfg(target_os = "linux")]
        Command::Setup { server, code, name, unattended } => {
            use cleandesk_agent::setup;
            if path != Config::default_path()? {
                bail!("setup does not work with --config, because the service would not use it");
            }
            setup::check()?;
            let new = server.zip(code);
            if new.is_none() && !path.exists() {
                bail!("this computer is not in a directory yet; add --server and --code");
            }
            println!("If your desktop asks, let CleanDesk share the screen and control the computer.");
            // First, because the code works only once.
            setup::approve()?;
            if let Some((server, code)) = new {
                let known = path.exists();
                let added = enroll(&path, &server, code, name, unattended).await;
                if known {
                    added.context(
                        "could not add this computer again. If it is in the directory already, run \
                         `cleandesk-agent setup` without options",
                    )?;
                } else {
                    added?;
                }
            }
            setup::start()?;
            println!("The CleanDesk agent is running and will start with your desktop.");
        }
        Command::Enroll { server, code, name, unattended } => {
            enroll(&path, &server, code, name, unattended).await?;
            if cfg!(windows) {
                println!("Next: cleandesk-agent install");
            } else if cfg!(target_os = "macos") {
                println!("Next: packaging/macos/install.sh");
            } else {
                println!("Next: cleandesk-agent authorize, then cleandesk-agent run");
            }
        }
        Command::Authorize => {
            Backend::Native.open(&Caller::new("", "CleanDesk")).await?;
            println!("Screen sharing is approved.");
        }
        Command::Run { bind, port, test_pattern, .. } => {
            info!("this is CleanDesk {}", env!("CARGO_PKG_VERSION"));
            let config = Config::load(&path)?;
            let listener = listen(bind, port).await;
            let backend = if test_pattern { test_backend() } else { Backend::Native };
            cleandesk_agent::run(config, path, listener, backend).await?;
            leave().await?;
        }
        #[cfg(windows)]
        Command::Clipboard => cleandesk_agent::desktop::clipboard_helper::run().await?,
        #[cfg(windows)]
        Command::Files => cleandesk_agent::files::helper::run().await?,
        #[cfg(windows)]
        Command::Install | Command::Uninstall | Command::Service => unreachable!("handled in main"),
        #[cfg(target_os = "macos")]
        Command::InfoPlist => unreachable!("handled in main"),
        Command::Start | Command::Licences | Command::Chat | Command::Call => unreachable!("handled in main"),
    }
    Ok(())
}

/// Ends the agent in a way that nobody starts it again right away.
async fn leave() -> Result<std::convert::Infallible> {
    cleandesk_agent::update::quit();
    #[cfg(windows)]
    std::process::exit(cleandesk_agent::service::QUIT);
    #[cfg(not(windows))]
    {
        if cleandesk_service::stop().context("could not stop the service, so the agent comes back")? {
            // The end comes from there.
            tokio::time::sleep(Duration::from_secs(20)).await;
        }
        std::process::exit(0);
    }
}

async fn enroll(
    path: &Path,
    server: &str,
    code: String,
    name: Option<String>,
    unattended: bool,
) -> Result<()> {
    let name = name.unwrap_or_else(|| {
        let host = gethostname::gethostname().to_string_lossy().into_owned();
        // macOS adds this.
        host.strip_suffix(".local").map(str::to_owned).unwrap_or(host)
    });
    let access = if unattended { Access::Unattended } else { Access::Ask };
    let server = net::server_address(server);
    // Before using up the code, so that a failure here can be retried.
    #[cfg(windows)]
    if path == Config::default_path()? {
        cleandesk_agent::service::prepare_data_dir()?;
    }
    let mut config = cleandesk_agent::enroll(&server, Secret::from(code), name, access).await?;
    // What someone here has chosen stays.
    config.ask_first = match Config::load(path) {
        Ok(before) => before.ask_first,
        // It is there but damaged, so nobody knows. Being asked too often does no harm.
        Err(_) => path.exists(),
    };
    config.save(path)?;
    println!("Added to the directory.");
    Ok(())
}

/// Keeps trying, because at startup Tailscale is often not ready yet.
async fn listen(bind: Option<IpAddr>, port: u16) -> TcpListener {
    loop {
        let attempt = async {
            let address = net::listen_address(bind, port)?;
            if !net::is_private(address.ip()) {
                warn!("{} is outside the tailnet, so traffic will not be encrypted", address.ip());
            }
            TcpListener::bind(address).await.with_context(|| format!("could not listen on {address}"))
        };
        match attempt.await {
            Ok(listener) => return listener,
            Err(e) => warn!("{e:#}; retrying in 5s"),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

fn test_backend() -> Backend {
    let (input, mut events) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            info!("input: {event:?}");
        }
    });
    let tray = tokio::sync::mpsc::unbounded_channel().0;
    let (keyboard, phone) = <(_, OwnPhone)>::default();
    // Someone who agrees to every call after a moment. Nothing is recorded, it is only a tone.
    tokio::spawn({
        let phone = phone.clone();
        async move {
            loop {
                tokio::time::sleep(Duration::from_secs(3)).await;
                phone.answer(true);
            }
        }
    });
    Backend::TestPattern { answer: Answer::Once, input, tray, keyboard, phone }
}
