use anyhow::{Context, Result, bail, ensure};
use onedrive_fuse::sharing::{Access, Direct, Grant, Removal, Reply, Request, Section, send};
use std::{
    io::{self, BufRead, Write},
    os::{
        fd::AsRawFd,
        unix::{fs::MetadataExt, net::UnixStream},
    },
    path::Path,
};

#[derive(clap::Subcommand)]
pub enum Command {
    /// Change or remove one person's direct access after confirmation.
    Direct {
        path: String,
        /// Choose the new access level or remove the direct grant.
        #[arg(value_parser = ["view", "edit", "remove"])]
        role: String,
    },
    /// Review a sharing link and disable it or remove a named recipient.
    Revoke { path: String },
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
        /// Prompt for a one-line invitation message.
        #[arg(long, conflicts_with = "no_email")]
        message: bool,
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

fn prompt(input: &mut impl BufRead, output: &mut impl Write, label: &str) -> Result<String> {
    write!(output, "{label}")?;
    output.flush()?;
    let mut line = String::new();
    // Enough for twenty maximum-length addresses. Abort on overflow so
    // the remainder cannot be consumed by the next prompt.
    let read = io::Read::take(input, 8193).read_line(&mut line)?;
    ensure!(read <= 8192, "Input too long. No change made.");
    Ok(line.trim().to_owned())
}

fn invite(
    input: &mut impl BufRead,
    output: &mut impl Write,
    edit: bool,
    notify: bool,
    message: bool,
) -> Result<Grant> {
    let addresses = prompt(
        input,
        output,
        "Recipient email addresses, separated by commas: ",
    )?;
    Ok(Grant::Invite {
        emails: addresses.split(',').map(|e| e.trim().to_owned()).collect(),
        edit,
        notify,
        message: if message {
            prompt(
                input,
                output,
                "Invitation message (one line, up to 500 characters): ",
            )?
        } else {
            String::new()
        },
    })
}

fn confirm_message(
    input: &mut impl BufRead,
    output: &mut impl Write,
    grant: &Grant,
    path: &str,
    folder: bool,
    code: u32,
) -> Result<bool> {
    let Grant::Invite { message, .. } = grant else {
        bail!("Expected an invitation");
    };
    writeln!(output, "Invitation message: {message:?}")?;
    writeln!(output, "{}", grant.confirmation(path, folder))?;
    let phrase = format!("send {:06}", code % 1_000_000);
    let answer = prompt(
        input,
        output,
        &format!("Type '{phrase}' to confirm, or Enter to cancel: "),
    )?;
    ensure!(
        answer.is_empty() || answer == phrase,
        "Confirmation did not match. No invitation sent."
    );
    Ok(!answer.is_empty())
}

fn identity_key(name: &str) -> String {
    use caseless::Caseless;
    use icu_properties::{CodePointSetData, props::DefaultIgnorableCodePoint};
    use unicode_normalization::UnicodeNormalization;
    let invisible = CodePointSetData::new::<DefaultIgnorableCodePoint>();
    let visible: String = name.chars().filter(|&c| !invisible.contains(c)).collect();
    // Keep the spaces around legacy separators until after splitting:
    // an invisible-only first name must remain an empty segment.
    visible.nfd().default_case_fold().nfd().collect()
}

fn review_direct(
    path: &str,
    role: Direct,
    access: Access,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<Option<Request>> {
    let ticket = access
        .ticket
        .context("Changing access requires a writable mount.")?;
    // Count all visible people before filtering by role, including owners.
    let mut counts = std::collections::HashMap::new();
    let mut candidates = Vec::new();
    for (index, p) in access.permissions.iter().enumerate() {
        if p.section != Section::People {
            continue;
        }
        if p.associated_identities.is_empty() {
            // Legacy replies can contain several people in one description.
            // Count every segment, even if that excludes a name like "Owner".
            for (part, name) in identity_key(&p.description).split(" · ").enumerate() {
                let key = name.trim().to_owned();
                *counts.entry(key.clone()).or_insert(0usize) += 1;
                if part == 0 && role.allowed(p.can_edit) {
                    candidates.push((index, key));
                }
            }
            continue;
        }
        for name in &p.associated_identities {
            let key = identity_key(name).trim().to_owned();
            *counts.entry(key.clone()).or_insert(0usize) += 1;
            if p.associated_identities.len() == 1 && role.allowed(p.can_edit) {
                candidates.push((index, key));
            }
        }
    }
    let mut options = Vec::new();
    for (index, key) in candidates {
        if !key.is_empty() && counts[&key] == 1 {
            options.push(index);
            writeln!(
                output,
                "{}. {:?}",
                options.len(),
                access.permissions[index].description
            )?;
        }
    }
    ensure!(
        !options.is_empty(),
        "No eligible direct permissions for this change. Check access in OneDrive."
    );
    let selection = prompt(
        input,
        output,
        "Choose a person by number, or press Enter to cancel: ",
    )?;
    if selection.is_empty() {
        return Ok(None);
    }
    // Preserve the index into the original review, even when entries are hidden.
    let &index = selection
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .and_then(|i| options.get(i))
        .context("Invalid choice")?;
    let person = &access.permissions[index].description;
    let action = match role {
        Direct::Edit => "Allow editing",
        Direct::View => "Change to view only",
        Direct::Remove => "Remove direct access",
    };
    writeln!(output, "{path:?}\n{person:?}")?;
    if access.folder {
        writeln!(
            output,
            "This can affect current and future folder contents."
        )?;
    }
    writeln!(
        output,
        "Other permissions, links and group access remain unchanged."
    )?;
    let answer = prompt(input, output, &format!("{action}? [y/N]: "))?;
    Ok(
        matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes").then_some(
            Request::ChangeRole {
                ticket,
                index,
                role,
            },
        ),
    )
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
            Self::Direct { path, .. }
            | Self::Revoke { path }
            | Self::List { path, .. }
            | Self::Invite { path, .. }
            | Self::Link { path, .. } => path,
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
            let mut section = None;
            for p in access.permissions {
                if section != Some(p.section) {
                    println!("{}:", p.section.title());
                    section = Some(p.section);
                }
                println!("{}", p.description);
                if links && let Some(url) = p.link {
                    println!("  {url}")
                }
            }
            return Ok(());
        }
        if let Self::Direct { ref role, .. } = self {
            let role = match role.as_str() {
                "edit" => Direct::Edit,
                "view" => Direct::View,
                "remove" => Direct::Remove,
                _ => bail!("Invalid role"),
            };
            let Some(request) = review_direct(
                path,
                role,
                access,
                &mut io::stdin().lock(),
                &mut io::stderr().lock(),
            )?
            else {
                return Ok(());
            };
            return match send(&device, Some(pid), &request)
                .context("Check access before retrying; the change may have succeeded.")?
            {
                Reply::RoleChanged => {
                    println!("Direct access updated.");
                    Ok(())
                }
                Reply::Failed(msg) => bail!("{msg}"),
                _ => bail!("Unexpected sharing response"),
            };
        }
        let ticket = access
            .ticket
            .context("Changing access requires a writable mount.")?;
        if let Self::Revoke { .. } = self {
            let mut options = Vec::new();
            for (index, p) in access
                .permissions
                .iter()
                .enumerate()
                .filter(|(_, p)| p.removable)
            {
                eprintln!("{}", p.description);
                for (i, email) in p.recipients.iter().enumerate() {
                    options.push((index, Removal::Recipient(i)));
                    eprintln!("  {}. Remove {email} from this link", options.len());
                }
                options.push((index, Removal::DisableLink));
                eprintln!("  {}. Disable this link for everyone", options.len());
            }
            ensure!(!options.is_empty(), "No removable sharing links visible.");
            eprint!("Choose an action by number, or press Enter to cancel: ");
            io::stderr().flush()?;
            let mut input = String::new();
            io::stdin().read_line(&mut input)?;
            if input.trim().is_empty() {
                return Ok(());
            }
            let choice = input.trim().parse::<usize>()?;
            let &(index, action) = options
                .get(choice.wrapping_sub(1))
                .context("Invalid choice")?;
            eprint!(
                "{}\n{}? [y/N]: ",
                action.confirmation(path, &access.permissions[index]),
                action.label()
            );
            io::stderr().flush()?;
            input.clear();
            io::stdin().read_line(&mut input)?;
            if !matches!(input.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                return Ok(());
            }
            match send(
                &device,
                Some(pid),
                &Request::Revoke {
                    ticket,
                    index,
                    action,
                },
            )
            .context("Check access before retrying.")?
            {
                Reply::Revoked => println!("Access through this link was removed."),
                Reply::Failed(msg) => bail!("{msg}"),
                _ => bail!("Unexpected sharing response"),
            }
            return Ok(());
        }
        let with_message = matches!(self, Self::Invite { message: true, .. });
        let grant = match self {
            Self::Invite {
                edit,
                no_email,
                message,
                ..
            } => invite(
                &mut io::stdin().lock(),
                &mut io::stderr().lock(),
                edit,
                !no_email,
                message,
            )?,
            Self::Link {
                organization, edit, ..
            } => Grant::Link { organization, edit },
            _ => unreachable!(),
        };
        grant.validate(access.work)?;
        let confirmed = if with_message {
            // A second pasted line must not double as consent.
            let code = getrandom::u32()
                .map_err(|_| anyhow::anyhow!("Cannot generate confirmation code"))?;
            confirm_message(
                &mut io::stdin().lock(),
                &mut io::stderr().lock(),
                &grant,
                path,
                access.folder,
                code,
            )?
        } else {
            let answer = prompt(
                &mut io::stdin().lock(),
                &mut io::stderr().lock(),
                &format!("{} [y/N]: ", grant.confirmation(path, access.folder)),
            )?;
            matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes")
        };
        if !confirmed {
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use onedrive_fuse::sharing::Permission;

    fn access() -> Access {
        let person = |description: &str, can_edit| Permission {
            description: description.into(),
            can_edit,
            section: Section::People,
            ..Default::default()
        };
        Access {
            permissions: vec![
                person("Owner", None),
                person("Sam · Can edit", Some(true)),
                Permission {
                    section: Section::Links,
                    description: "Sharing link".into(),
                    link: Some("sensitive".into()),
                    removable: true,
                    ..Default::default()
                },
                person("Lee · Can view", Some(false)),
            ],
            ticket: Some("review".into()),
            folder: true,
            work: false,
        }
    }

    #[test]
    fn direct_changes_keep_the_original_review_index() -> Result<()> {
        for (role, choice, expected, action) in [
            (Direct::Edit, "1", 3, "Allow editing"),
            (Direct::View, "1", 1, "Change to view only"),
            (Direct::Remove, "2", 3, "Remove direct access"),
        ] {
            let mut output = Vec::new();
            let input = format!("{choice}\nyes\n");
            let req = review_direct("/docs", role, access(), &mut input.as_bytes(), &mut output)?;
            assert!(
                matches!(req,Some(Request::ChangeRole{index,role:r,ticket}) if index==expected && role==r && ticket=="review")
            );
            let text = String::from_utf8(output)?;
            assert!(
                text.contains(action) && text.contains("/docs") && text.contains("folder contents")
            );
            assert!(
                !text.contains("Owner")
                    && !text.contains("sensitive")
                    && !text.contains("Sharing link")
            );
        }
        Ok(())
    }

    #[test]
    fn direct_changes_fail_closed_without_a_unique_confirmed_selection() -> Result<()> {
        let review = |access, input: &str| {
            review_direct(
                "/docs",
                Direct::Edit,
                access,
                &mut input.as_bytes(),
                &mut Vec::new(),
            )
        };
        for input in ["", "\n", "1\n", "1\nn\n", "1\n\n"] {
            assert!(review(access(), input)?.is_none());
        }
        for input in ["0\ny\n", "2\ny\n", "bad\ny\n"] {
            assert!(review(access(), input).is_err());
        }
        let mut readonly = access();
        readonly.ticket = None;
        assert!(review(readonly, "1\ny\n").is_err());
        let mut duplicate = access();
        duplicate.permissions.push(duplicate.permissions[3].clone());
        assert!(review(duplicate, "1\ny\n").is_err());
        let mut same_name = access();
        same_name.permissions[1].description = "Lee · Can edit · Expires tomorrow".into();
        assert!(review(same_name, "1\ny\n").is_err());
        let mut unicode = access();
        unicode.permissions[1].description = "JOSÉ · Can edit".into();
        unicode.permissions[3].description = "Jose\u{301} · Can view".into();
        assert!(review(unicode, "1\ny\n").is_err());
        let mut invisible = access();
        invisible.permissions[1].description = "Le\u{200b}e · Can edit".into();
        assert!(review(invisible, "1\ny\n").is_err());
        let mut legacy = access();
        legacy.permissions[0].description = "Alex · Lee · Can view".into();
        assert!(review(legacy, "1\ny\n").is_err());
        let mut separator = access();
        separator.permissions[1].description = "Lee · Sales · Can edit".into();
        separator.permissions[3].description = "Lee ·\u{200b} Sales · Can view".into();
        assert!(review(separator, "1\ny\n").is_err());
        for role in [Direct::Edit, Direct::Remove] {
            let mut hidden = access();
            hidden.permissions = vec![hidden.permissions[3].clone()];
            hidden.permissions[0].description = "\u{200b} · Can view".into();
            assert!(
                review_direct("/docs", role, hidden, &mut &b"1\ny\n"[..], &mut Vec::new()).is_err()
            );
        }
        let mut none = access();
        none.permissions.pop();
        assert!(review(none, "1\ny\n").is_err());
        Ok(())
    }

    #[test]
    fn structured_duplicates_are_hidden_across_roles_owners_and_multiple_people() -> Result<()> {
        for (names, role) in [
            (vec!["Sam"], Some(false)),
            (vec!["Sam"], None),
            (vec!["Alex", "Sam"], None),
        ] {
            let mut list = access();
            list.permissions[1].associated_identities = vec!["Sam".into()];
            list.permissions[3].associated_identities = vec!["Lee".into()];
            list.permissions[0].associated_identities =
                names.into_iter().map(String::from).collect();
            list.permissions[0].can_edit = role;
            let request = review_direct(
                "/docs",
                Direct::Remove,
                list,
                &mut &b"1\nyes\n"[..],
                &mut Vec::new(),
            )?;
            assert!(matches!(
                request,
                Some(Request::ChangeRole { index: 3, .. })
            ));
        }
        Ok(())
    }

    #[test]
    fn oversized_prompt_aborts_before_confirmation() {
        let text = format!("test@example.org\n{}\nyes\n", "a".repeat(9000));
        assert!(invite(&mut text.as_bytes(), &mut Vec::new(), false, true, true).is_err());
    }

    #[test]
    fn only_unique_people_are_numbered_and_names_can_contain_separators() -> Result<()> {
        let mut list = access();
        list.permissions.push(list.permissions[1].clone());
        let mut output = Vec::new();
        let request = review_direct(
            "/docs",
            Direct::Remove,
            list,
            &mut &b"1\nyes\n"[..],
            &mut output,
        )?;
        assert!(matches!(
            request,
            Some(Request::ChangeRole { index: 3, .. })
        ));
        assert!(!String::from_utf8(output)?.contains("Sam"));
        let mut list = access();
        for (index, name, role) in [
            (1, "Sam · Sales <a@example.org>", "Can edit"),
            (3, "Sam · Engineering <b@example.org>", "Can view"),
        ] {
            list.permissions[index].associated_identities = vec![name.into()];
            list.permissions[index].description = format!("{name} · {role}");
        }
        let request = review_direct(
            "/docs",
            Direct::Remove,
            list,
            &mut &b"2\nyes\n"[..],
            &mut Vec::new(),
        )?;
        assert!(matches!(
            request,
            Some(Request::ChangeRole { index: 3, .. })
        ));
        Ok(())
    }

    #[test]
    fn pasted_lines_cannot_confirm_an_invitation_with_yes() -> Result<()> {
        for (answer, expected) in [
            ("yes", None),
            ("", Some(false)),
            ("send 000001", None),
            ("send 000042", Some(true)),
        ] {
            let text = format!("test@example.org\nPlease review\n{answer}\n");
            let mut input = text.as_bytes();
            let mut output = Vec::new();
            let grant = invite(&mut input, &mut output, false, true, true)?;
            grant.validate(false)?;
            assert_eq!(
                confirm_message(&mut input, &mut output, &grant, "/docs", true, 42).ok(),
                expected
            );
            let review = String::from_utf8(output)?;
            assert!(review.contains("\"Please review\"") && review.contains("send 000042"));
        }
        Ok(())
    }

    #[test]
    fn invitation_message_is_optional_and_validated_before_confirmation() -> Result<()> {
        for (ask, line, expected) in [
            (true, "Please review", "Please review"),
            (true, "", ""),
            (false, "yes", ""),
        ] {
            let text = format!("test@example.org\n{line}\n");
            let mut input = text.as_bytes();
            let grant = invite(&mut input, &mut Vec::new(), false, true, ask)?;
            grant.validate(false)?;
            assert!(
                matches!(grant, Grant::Invite {message, notify:true, edit:false, ..} if message == expected)
            );
            if !ask {
                assert_eq!(input, b"yes\n");
            }
        }
        for message in ["x".repeat(501), "a\u{2028}b".into(), "a\u{2029}b".into()] {
            let text = format!("test@example.org\n{message}\n");
            assert!(
                invite(&mut text.as_bytes(), &mut Vec::new(), false, true, true)?
                    .validate(false)
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn sharing_arguments_require_an_explicit_role_and_email_for_messages() {
        let parse = |args: &str| {
            crate::Cli::try_parse_from(
                ["onedrive-fuse", "share"]
                    .into_iter()
                    .chain(args.split_whitespace()),
            )
        };
        assert!(parse("direct /docs edit").is_ok());
        assert!(parse("direct /docs").is_err());
        assert!(parse("direct /docs owner").is_err());
        assert!(parse("invite /docs --message").is_ok());
        assert!(parse("invite /docs --message --no-email").is_err());
    }
}
