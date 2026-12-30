use std::net::IpAddr;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use cleandesk_proto::{Purpose, SERVER_PORT, net};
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
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().init();
    let cli = Cli::parse();
    let path = match cli.db {
        Some(path) => path,
        None => dirs::data_dir().context("no data directory; pass --db")?.join("cleandesk/server.db"),
    };
    let db = Db::open(&path)?;

    match cli.command {
        Command::Serve { bind, port, updates } => {
            let address = net::listen_address(bind, port)?;
            if !net::is_private(address.ip()) {
                warn!("{} is outside the tailnet, so traffic will not be encrypted", address.ip());
            }
            let listener =
                TcpListener::bind(address).await.with_context(|| format!("could not listen on {address}"))?;
            info!("listening on {address}, database {}", path.display());
            let updates = updates.unwrap_or_else(|| path.with_file_name("updates"));
            cleandesk_server::serve(listener, db, updates).await?;
        }
        Command::EnrollCode => {
            let code = db.create_code(Purpose::Computer)?.0;
            println!("{}", code.expose());
            // Not where a script would read the code.
            eprintln!("{}", enroll_help(net::tailnet_ip(), code.expose()));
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
        Command::Share { viewer, computer } => {
            println!("{viewer} can now connect to {}", db.share(&viewer, &computer, true)?);
        }
        Command::Unshare { viewer, computer } => {
            println!("{viewer} can no longer connect to {}", db.share(&viewer, &computer, false)?);
        }
    }
    Ok(())
}

/// What to do with a code. The server is only known by its address here, and only if it uses the usual one.
fn enroll_help(server: Option<IpAddr>, code: &str) -> String {
    let server = match server {
        Some(IpAddr::V4(ip)) => ip.to_string(),
        // In quotes, because of the brackets.
        Some(IpAddr::V6(ip)) => format!("\"[{ip}]:{SERVER_PORT}\""),
        None => "SERVER".into(),
    };
    let options = format!("--server {server} --code {code}");
    format!(
        "\nOn the computer, run:\n  Linux:       cleandesk-agent setup {options}\n  Windows:     \
         cleandesk-agent.exe enroll {options}\n  Mac:         cleandesk-agent enroll {options}"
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
        let help = enroll_help(Some("100.64.0.1".parse().unwrap()), "7k3m-9p2x");
        assert!(help.contains("cleandesk-agent setup --server 100.64.0.1 --code 7k3m-9p2x\n"), "{help}");
        let help = enroll_help(Some("fd7a:115c:a1e0::1".parse().unwrap()), "7k3m-9p2x");
        assert!(help.contains("--server \"[fd7a:115c:a1e0::1]:7420\" --code"), "{help}");
    }
}
