//! Shared by the two binaries. One JSON record per line over private pipes.
//! Never pass OAuth tokens, device credentials or keyring data to the GUI.
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Bind destructive confirmation to the displayed settings and journal.
/// Journal contents may change during a scan, so only identify its file.
pub fn removal_identity(config: &std::fs::Metadata, journal: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!(
        "{}-{}-{}-{}-{}-{}",
        config.dev(),
        config.ino(),
        config.ctime(),
        config.ctime_nsec(),
        journal.dev(),
        journal.ino()
    )
}

/// Public Microsoft application registration shared by the CLI and desktop.
pub const DEFAULT_CLIENT_ID: &str = "9643f2f6-6b3c-42c3-a52e-5e00d5bd2f96";
pub const DEFAULT_THUMBNAIL_LIMIT: std::num::NonZeroU16 =
    std::num::NonZeroU16::new(10_000).unwrap();

#[derive(Clone, Copy, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    #[default]
    ReadOnly,
    Write,
    WriteBack,
}

#[derive(Clone, Copy, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Indexing {
    ExcludeAll,
    Selected,
    #[default]
    Allow,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum VideoDownloads {
    Conservative,
    #[default]
    Balanced,
    Aggressive,
}

impl VideoDownloads {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Conservative => "conservative",
            Self::Balanced => "balanced",
            Self::Aggressive => "aggressive",
        }
    }
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
pub struct Account {
    pub client_id: String,
    pub tenant: String,
    pub site: Option<String>,
    pub mode: Mode,
    pub shared_folders: Option<bool>,
    pub remember: bool,
    pub fresh: bool,
    #[serde(default)]
    pub browser: bool,
}

impl Account {
    pub fn matches_registration(&self, client_id: &str, tenant: &str) -> bool {
        self.client_id.trim().eq_ignore_ascii_case(client_id.trim())
            && self.tenant.trim().eq_ignore_ascii_case(tenant.trim())
    }
}

#[derive(Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct DirectoryRules {
    pub local_only: Vec<String>,
    pub developer_compatibility: bool,
    pub ignore_file: Option<PathBuf>,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
pub struct Options {
    // None means an older peer did not send any directory settings.
    pub directory_rules: Option<DirectoryRules>,
    pub folder: String,
    pub mountpoint: PathBuf,
    pub cache_mib: u32,
    pub cache_free_percent: Option<u8>,
    #[serde(default)]
    pub fixed_cache: bool,
    // Missing from older helpers: preserve the profile's existing choice.
    pub no_trash: Option<bool>,
    pub indexing: Option<Indexing>,
    pub cloud_thumbnails: Option<bool>,
    pub video_downloads: Option<VideoDownloads>,
    pub thumbnail_limit: Option<std::num::NonZeroU16>,
    pub pin: bool,
    pub login: bool,
    pub mount: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "request", rename_all = "snake_case")]
pub enum Request {
    Connect(Account),
    ConnectLink {
        account: Account,
        link: String,
    },
    Select {
        index: usize,
    },
    Browse {
        folder: String,
    },
    /// Use the saved profile as-is, without rewriting its configuration.
    Mount,
    Finish(Options),
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Reply {
    Profile {
        account: Account,
        options: Options,
        library: bool,
        #[serde(default)]
        link_profile: bool,
        local: bool,
        managed: bool,
    },
    Code {
        code: String,
        // Older clients sent only the user code.
        verification_uri: Option<String>,
    },
    Browser {
        url: String,
    },
    Libraries {
        names: Vec<String>,
    },
    Connected {
        link_name: Option<String>,
        #[serde(default)]
        supports_indexing: bool,
        #[serde(default)]
        supports_video_downloads: bool,
        #[serde(default)]
        supports_directory_rules: bool,
    },
    Folders {
        names: Vec<String>,
    },
    Invalid {
        message: String,
    },
    Progress {
        message: String,
    },
    Done {
        /// Validated, canonical destination when a mount was requested.
        mountpoint: Option<PathBuf>,
        /// The profile's private activity socket identifies the intended process.
        state: Option<PathBuf>,
    },
    Error {
        message: String,
    },
}
