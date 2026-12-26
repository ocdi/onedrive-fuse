//! Private sharing protocol, also compiled into the GTK helper. No credentials
//! leave the mount. Never derive Debug on requests or replies containing links.
use anyhow::{Context, Result, ensure};
use rustix::{net::sockopt::socket_peercred, process::getuid};
use serde::{Deserialize, Serialize};
use std::{
    io::{Read, Write},
    net::Shutdown,
    os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixStream},
    },
    time::Duration,
};

#[derive(Serialize, Deserialize)]
pub enum Request {
    Inspect(String),
    Add {
        ticket: String,
        grant: Grant,
    },
    Revoke {
        ticket: String,
        index: usize,
        action: Removal,
    },
    ChangeRole {
        ticket: String,
        index: usize,
        role: Direct,
    },
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum Direct {
    View,
    Edit,
    Remove,
}

impl Direct {
    pub fn allowed(self, current: Option<bool>) -> bool {
        matches!(
            (current, self),
            (Some(true), Self::View) | (Some(false), Self::Edit) | (Some(_), Self::Remove)
        )
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum Removal {
    DisableLink,
    Recipient(usize),
}

impl Removal {
    pub fn label(self) -> &'static str {
        match self {
            Self::DisableLink => "Disable link",
            Self::Recipient(_) => "Remove person",
        }
    }
    pub fn confirmation(self, path: &str, p: &Permission) -> String {
        let effect = match self {
            Self::DisableLink => "This link will stop working for everyone who has it.".to_owned(),
            Self::Recipient(i) => format!("Remove {} from this link only?", p.recipients[i]),
        };
        format!(
            "{path:?}\n{}\n\n{effect}\nOther links, direct permissions and group access remain unchanged.",
            p.description
        )
    }
}

#[derive(Serialize, Deserialize)]
pub enum Grant {
    Invite {
        emails: Vec<String>,
        edit: bool,
        notify: bool,
        message: String,
    },
    Link {
        organization: bool,
        edit: bool,
    },
}

impl Grant {
    pub fn validate(&self, work: bool) -> Result<()> {
        match self {
            Self::Invite {
                emails,
                notify,
                message,
                ..
            } => {
                ensure!(
                    (1..=20).contains(&emails.len()),
                    "Enter 1 to 20 email addresses."
                );
                for email in emails {
                    let (user, domain) = email
                        .split_once('@')
                        .context("Enter a valid email address.")?;
                    ensure!(
                        email.len() <= 254
                            && !user.is_empty()
                            && !domain.is_empty()
                            && user
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b".-_+'%".contains(&b))
                            && domain.split('.').all(|s| !s.is_empty()
                                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')),
                        "Check the recipient email addresses."
                    );
                }
                ensure!(
                    (*notify || message.is_empty())
                        && message.chars().count() <= 500
                        && !message.chars().any(char::is_control)
                        && !message.contains(['\u{2028}', '\u{2029}']),
                    "Use a single line of up to 500 characters with email enabled."
                );
            }
            Self::Link { organization, .. } => ensure!(
                !organization || work,
                "Organization links require a work or school account."
            ),
        }
        Ok(())
    }

    pub fn confirmation(&self, path: &str, folder: bool) -> String {
        let (audience, edit) = match self {
            Self::Invite {
                emails,
                edit,
                notify,
                ..
            } => (
                format!(
                    "{} ({})",
                    emails.join(", "),
                    if *notify { "send email" } else { "no email" }
                ),
                *edit,
            ),
            Self::Link { organization, edit } => (
                if *organization {
                    "Anyone in your organization with the link"
                } else {
                    "Anyone with the link, without signing in"
                }
                .to_owned(),
                *edit,
            ),
        };
        format!(
            "{path:?}{}\n{audience}\nGrant {} access?{}",
            if folder {
                " — including current and future folder contents"
            } else {
                ""
            },
            if edit { "edit" } else { "view" },
            if matches!(self, Self::Link { .. }) {
                " OneDrive may reuse an existing link."
            } else {
                ""
            }
        )
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Section {
    People,
    Groups,
    Links,
    #[default]
    Other,
}

impl Section {
    pub fn title(self) -> &'static str {
        match self {
            Self::People => "People",
            Self::Groups => "Groups / family",
            Self::Links => "Links",
            Self::Other => "Other permissions",
        }
    }
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Permission {
    /// Current role, only for a changeable individual permission.
    #[serde(default)]
    pub can_edit: Option<bool>,
    #[serde(skip)]
    pub principal: Option<String>,
    // Personal's owner URL is evidence for classification, never a share link.
    #[serde(skip)]
    pub owner_url: Option<String>,
    #[serde(default)]
    pub section: Section,
    #[serde(default)]
    pub associated_identities: Vec<String>,
    #[serde(default)]
    pub password_required: Option<bool>,
    #[serde(default)]
    pub expiration: Option<String>,
    pub description: String,
    pub link: Option<String>,
    // Keep the permission ID on the mount, bound to the original review.
    #[serde(skip)]
    pub id: Option<String>,
    #[serde(default)]
    pub removable: bool,
    #[serde(default)]
    pub recipients: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Access {
    pub permissions: Vec<Permission>,
    pub ticket: Option<String>,
    pub folder: bool,
    pub work: bool,
}

#[derive(Serialize, Deserialize)]
pub enum Reply {
    Access(Access),
    Invited,
    Revoked,
    RoleChanged,
    Link { url: String, created: bool },
    Partial,
    Failed(String),
}

pub fn send(device: &str, pid: Option<i32>, request: &Request) -> Result<Reply> {
    ensure!(
        device
            .split_once(':')
            .is_some_and(|(a, b)| a.parse::<u32>().is_ok() && b.parse::<u32>().is_ok()),
        "Invalid mount"
    );
    let uid = getuid();
    let addr = SocketAddr::from_abstract_name(format!(
        "onedrive-fuse.share.v1.{}.{device}",
        uid.as_raw()
    ))?;
    let mut stream = UnixStream::connect_addr(&addr)
        .context("Sharing unavailable. Check the mounted profile and client version.")?;
    let peer = socket_peercred(&stream)?;
    ensure!(
        peer.uid == uid && pid.is_none_or(|p| peer.pid.as_raw_pid() == p),
        "Unexpected mount"
    );
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    stream.set_read_timeout(Some(Duration::from_secs(120)))?;
    let data = serde_json::to_vec(request)?;
    ensure!(data.len() <= 32768, "Selection too large");
    stream.write_all(&data)?;
    stream.shutdown(Shutdown::Write)?;
    let mut data = Vec::new();
    stream.take(8 * 1024 * 1024).read_to_end(&mut data)?;
    Ok(serde_json::from_slice(&data)?)
}
