use std::net::IpAddr;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use cleandesk_proto::{SERVER_PORT, net};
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
    /// Create a code that adds one computer to the directory. Valid for an hour
    EnrollCode,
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
        Command::EnrollCode => println!("{}", db.create_enroll_code()?.expose()),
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
        Command::Share { viewer, computer } => {
            println!("{viewer} can now connect to {}", db.share(&viewer, &computer, true)?);
        }
        Command::Unshare { viewer, computer } => {
            println!("{viewer} can no longer connect to {}", db.share(&viewer, &computer, false)?);
        }
    }
    Ok(())
}
