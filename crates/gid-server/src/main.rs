//! `gid-server serve` runs the API; the other subcommands administer
//! namespaces and members on the server machine (there is no admin API).

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use gid_server::store::{Role, Store};

#[derive(Parser)]
#[command(name = "gid-server", version, about = "Shared project graphs for gid / RustClaw")]
struct Cli {
    /// Data directory: one subdirectory per project.
    #[arg(long, env = "GID_SERVER_DATA", default_value = "/var/lib/gid-server")]
    data: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the HTTP API.
    Serve {
        /// Keep it on loopback behind a TLS proxy (Caddy).
        #[arg(long, default_value = "127.0.0.1:7700")]
        listen: SocketAddr,
        /// Client IP from X-Forwarded-For (set when behind the proxy).
        #[arg(long)]
        behind_proxy: bool,
    },
    /// Create a shared project; prints the owner's token once.
    Create { ns: String, #[arg(long)] owner: String },
    /// List projects.
    List,
    /// Member management.
    Member {
        #[command(subcommand)]
        cmd: MemberCmd,
    },
}

#[derive(Subcommand)]
enum MemberCmd {
    /// Add a member; prints their token once.
    Add { ns: String, name: String, #[arg(long, default_value = "writer")] role: String },
    /// Remove every token of a member.
    Remove { ns: String, name: String },
    List { ns: String },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let cli = Cli::parse();
    std::fs::create_dir_all(&cli.data)?;
    let store = Store::new(&cli.data);
    match cli.cmd {
        Cmd::Serve { listen, behind_proxy } => {
            let app = gid_server::api::App::new(store, behind_proxy);
            let l = tokio::net::TcpListener::bind(listen).await?;
            tracing::info!(%listen, data = %cli.data.display(), "gid-server listening");
            axum::serve(l, gid_server::api::router(app).into_make_service_with_connect_info::<SocketAddr>()).await?;
        }
        Cmd::Create { ns, owner } => {
            let n = store.create(&ns)?;
            let t = n.add_member(&owner, Role::Owner)?;
            println!("created {ns}\nowner {owner} token (shown once):\n{t}");
        }
        Cmd::List => for ns in store.list() { println!("{ns}"); },
        Cmd::Member { cmd } => match cmd {
            MemberCmd::Add { ns, name, role } => {
                let r = Role::parse(&role).ok_or_else(|| anyhow::anyhow!("role must be reader / writer / owner"))?;
                let n = store.get(&ns)?.ok_or_else(|| anyhow::anyhow!("no project {ns}"))?;
                let t = n.add_member(&name, r)?;
                println!("{name} ({role}) token for {ns} (shown once):\n{t}");
            }
            MemberCmd::Remove { ns, name } => {
                let n = store.get(&ns)?.ok_or_else(|| anyhow::anyhow!("no project {ns}"))?;
                println!("removed {} token(s)", n.remove_member(&name)?);
            }
            MemberCmd::List { ns } => {
                let n = store.get(&ns)?.ok_or_else(|| anyhow::anyhow!("no project {ns}"))?;
                for m in n.members()? { println!("{}\t{}", m.name, m.role.as_str()); }
            }
        },
    }
    Ok(())
}
