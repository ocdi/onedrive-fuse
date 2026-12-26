use anyhow::{Context, Result, bail, ensure};
use onedrive_fuse::sharing::{Grant, Reply, Request, send};
use std::{
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::{fs::MetadataExt, net::UnixStream},
    },
    path::Path,
};

#[derive(clap::Subcommand)]
pub enum Command {
    /// List visible permissions on a mount-relative path, e.g. /Documents.
    List {
        path: String,
        /// Print available sharing URLs (sensitive).
        #[arg(long)]
        links: bool,
    },
    /// Grant access to email addresses entered at the prompt.
    Invite {
        path: String,
        /// Grant edit access instead of view access.
        #[arg(long)]
        edit: bool,
        /// Grant access without emailing the recipients.
        #[arg(long)]
        no_email: bool,
    },
    /// Create or reuse a link after confirmation. Prints the resulting URL.
    Link {
        path: String,
        /// Grant edit access instead of view access.
        #[arg(long)]
        edit: bool,
        /// Anyone in the organization with the link (work accounts only).
        #[arg(long, required_unless_present = "anyone", conflicts_with = "anyone")]
        organization: bool,
        /// Anyone with the link can access the item without signing in.
        #[arg(long)]
        anyone: bool,
    },
}

impl Command {
    pub fn run(self, state: &Path, mount: Option<&Path>) -> Result<()> {
        let root = mount.context("No configured mountpoint")?.canonicalize()?;
        ensure!(
            crate::mountpoint::is_ours(&root)?,
            "Start this profile first."
        );
        let dev = root.metadata()?.dev();
        let device = format!("{}:{}", libc::major(dev), libc::minor(dev));
        let dir = std::fs::File::open(state)?;
        let socket =
            UnixStream::connect(format!("/proc/self/fd/{}/activity.sock", dir.as_raw_fd()))
                .context("Profile is not mounted")?;
        let pid = rustix::net::sockopt::socket_peercred(&socket)?
            .pid
            .as_raw_pid();
        drop(socket);
        let path = match &self {
            Self::List { path, .. } | Self::Invite { path, .. } | Self::Link { path, .. } => path,
        };
        let access = match send(&device, Some(pid), &Request::Inspect(path.clone()))? {
            Reply::Access(access) => access,
            Reply::Failed(msg) => bail!("{msg}"),
            _ => bail!("Unexpected sharing response"),
        };
        if let Self::List { links, .. } = self {
            println!("Visible permissions only. Microsoft may omit grants or inheritance details.");
            if access.permissions.is_empty() {
                println!("No permissions visible.")
            }
            for p in access.permissions {
                println!("{}", p.description);
                if links && let Some(url) = p.link {
                    println!("  {url}")
                }
            }
            return Ok(());
        }
        let ticket = access
            .ticket
            .context("Granting access requires a writable mount.")?;
        let grant = match self {
            Self::Invite { edit, no_email, .. } => {
                eprint!("Recipient email addresses, separated by commas: ");
                io::stderr().flush()?;
                let mut input = String::new();
                io::stdin().read_line(&mut input)?;
                Grant::Invite {
                    emails: input.split(',').map(|e| e.trim().to_owned()).collect(),
                    edit,
                    notify: !no_email,
                    message: String::new(),
                }
            }
            Self::Link {
                organization, edit, ..
            } => Grant::Link { organization, edit },
            _ => unreachable!(),
        };
        grant.validate(access.work)?;
        eprint!("{} [y/N]: ", grant.confirmation(path, access.folder));
        io::stderr().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            return Ok(());
        }
        match send(&device, Some(pid), &Request::Add { ticket, grant })
            .context("Check access before retrying; the change may have succeeded.")?
        {
            Reply::Invited => println!("Access granted."),
            Reply::Link { url, created } => {
                eprintln!(
                    "{}",
                    if created {
                        "Link created."
                    } else {
                        "Existing link returned."
                    }
                );
                println!("{url}");
            }
            Reply::Partial => bail!(
                "Some invitations or notifications failed. Check permissions before retrying."
            ),
            Reply::Failed(msg) => bail!("{msg}"),
            _ => bail!("Unexpected sharing response"),
        }
        Ok(())
    }
}
