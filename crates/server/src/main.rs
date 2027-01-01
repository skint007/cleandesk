use std::io::{IsTerminal, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use cleandesk_proto::{Purpose, SERVER_PORT, ServerSetting, net};
use cleandesk_server::Db;
use tokio::net::TcpListener;
use tracing::{info, warn};

/// CleanDesk directory server.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Database file [default: cleandesk/server.db in the user data directory]
    #[arg(long, env = "CLEANDESK_DB", global = true)]
    db: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server
    Serve {
        /// Address to listen on [default: this computer's Tailscale address]
        #[arg(long, env = "CLEANDESK_BIND")]
        bind: Option<IpAddr>,
        #[arg(long, default_value_t = SERVER_PORT)]
        port: u16,
        /// Folder with newer versions for the other computers, from `packaging/release.sh` [default: updates,
        /// next to the database]
        #[arg(long, env = "CLEANDESK_UPDATES")]
        updates: Option<PathBuf>,
    },
    /// Create a code that adds one computer to the directory. Works once, for an hour unless an admin changed that
    EnrollCode,
    /// Create a code that lets someone use the viewer, who only sees computers that are shared with them. Works
    /// once, for as long as the other codes
    Invite,
    /// Allow someone to use the viewer, and print their access token
    AddViewer {
        name: String,
        /// Allow connecting to every computer, and changing, renaming and removing them. Without this,
        /// they only see computers that you share with them
        #[arg(long)]
        admin: bool,
    },
    /// Show who can use the viewer
    ListViewers,
    /// Revoke a viewer's access
    RemoveViewer { name: String },
    /// Let a viewer connect to every computer, and manage the server
    MakeAdmin { name: String },
    /// Take that back. They keep what is shared with them
    MakeMember { name: String },
    /// Choose whether computers can get updates from this server. For when the viewer cannot connect, because it
    /// needs an update itself
    OfferUpdates {
        #[arg(action = clap::ArgAction::Set, value_parser = clap::builder::BoolishValueParser::new())]
        on: bool,
    },
    /// Let a viewer who is not an admin see and connect to a computer
    Share {
        viewer: String,
        /// Name or ID
        computer: String,
    },
    /// Take that back. Does not end a session that is already open
    Unshare {
        viewer: String,
        /// Name or ID
        computer: String,
    },
    /// Print the licences of everything that is built into CleanDesk
    Licences,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().init();
    let cli = Cli::parse();
    if matches!(cli.command, Command::Licences) {
        // Without a database, because it would create one.
        std::io::stdout().write_all(include_bytes!("../../../THIRD-PARTY-LICENCES.txt"))?;
        return Ok(());
    }
    let path = match cli.db {
        Some(path) => path,
        None => dirs::data_dir().context("no data directory; pass --db")?.join("cleandesk/server.db"),
    };
    let db = Db::open(&path)?;

    match cli.command {
        Command::Licences => unreachable!("handled above"),
        Command::Serve { bind, port, updates } => {
            let address = net::listen_address(bind, port)?;
            if !net::is_private(address.ip()) {
                warn!("{} is outside the tailnet, so traffic will not be encrypted", address.ip());
            }
            let listener =
                TcpListener::bind(address).await.with_context(|| format!("could not listen on {address}"))?;
            info!("listening on {address}, database {}", path.display());
            db.set_address(listener.local_addr()?)?;
            let updates = updates.unwrap_or_else(|| path.with_file_name("updates"));
            cleandesk_server::serve(listener, db, updates).await?;
        }
        Command::EnrollCode => {
            let code = db.create_code(Purpose::Computer)?.0;
            println!("{}", code.expose());
            // Only for people. A script should not have the code in its log.
            if std::io::stdout().is_terminal() {
                println!("{}", enroll_help(db.address()?.and_then(net::reachable), code.expose()));
            }
        }
        Command::Invite => println!("{}", db.create_code(Purpose::Person)?.0.expose()),
        Command::AddViewer { name, admin } => println!("{}", db.add_viewer(&name, admin)?.expose()),
        Command::ListViewers => {
            for viewer in db.viewers()? {
                if viewer.admin {
                    println!("{} (admin): every computer", viewer.name);
                    continue;
                }
                let shared: Vec<_> = db.devices_for(&viewer)?.into_iter().map(|device| device.name).collect();
                let shared = if shared.is_empty() { "nothing shared yet".into() } else { shared.join(", ") };
                println!("{}: {shared}", viewer.name);
            }
        }
        Command::RemoveViewer { name } => {
            if !db.remove_viewer(&name)? {
                bail!("there is no viewer called {name}");
            }
        }
        Command::MakeAdmin { name } => _ = db.set_admin(&find(&db, &name)?, true)?,
        Command::MakeMember { name } => {
            if !db.set_admin(&find(&db, &name)?, false)? {
                bail!("{name} is the only admin; make someone else an admin first");
            }
        }
        Command::OfferUpdates { on } => db.change_setting(ServerSetting::OfferUpdates(on))?,
        Command::Share { viewer, computer } => {
            println!("{viewer} can now connect to {}", db.share(&viewer, &computer, true)?);
        }
        Command::Unshare { viewer, computer } => {
            println!("{viewer} can no longer connect to {}", db.share(&viewer, &computer, false)?);
        }
    }
    Ok(())
}

/// What to do with a code.
fn enroll_help(server: Option<SocketAddr>, code: &str) -> String {
    let server = match server {
        // In quotes, because of the brackets.
        Some(address) if address.is_ipv6() => format!("\"{address}\""),
        Some(address) => address.to_string(),
        None => "SERVER".into(),
    };
    let options = format!("--server {server} --code {code}");
    // PowerShell needs the start to find a program in the current folder.
    format!(
        "\nTo add a computer, run this on it.\n\
         Linux, from the package:\n  cleandesk-agent setup {options}\n\
         Windows, as an administrator, where the program is:\n  .\\cleandesk-agent.exe enroll {options}\n  \
         .\\cleandesk-agent.exe install\n\
         Mac, in a copy of the source code:\n  cargo run --release -p cleandesk-agent -- enroll {options}\n  \
         packaging/macos/install.sh"
    )
}

/// The ID of the viewer with this name.
fn find(db: &Db, name: &str) -> Result<String> {
    let viewer = db.viewers()?.into_iter().find(|viewer| viewer.name == name);
    Ok(viewer.with_context(|| format!("there is no viewer called {name}"))?.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_can_be_copied() {
        let help = enroll_help(Some("100.64.0.1:9000".parse().unwrap()), "7k3m-9p2x");
        assert!(help.contains("cleandesk-agent setup --server 100.64.0.1:9000 --code 7k3m-9p2x\n"), "{help}");
        let help = enroll_help(Some("[fd7a:115c:a1e0::1]:7420".parse().unwrap()), "7k3m-9p2x");
        assert!(help.contains("--server \"[fd7a:115c:a1e0::1]:7420\" --code"), "{help}");
    }
}
