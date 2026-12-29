// Modified in OxMCP.
use std::collections::BTreeSet;

#[cfg(not(unix))]
use anyhow::bail;
#[cfg(unix)]
use anyhow::Context;
use anyhow::Result;

/// The local users and groups a mount shares with, resolved at startup from
/// `--share-user` and `--share-group`. They add to the mounting user and root,
/// whom the adapter admits on its own.
#[derive(Clone, Debug)]
pub struct ShareUsers {
    users: BTreeSet<u32>,
    groups: BTreeSet<u32>,
}

/// The local caller of one tool call, for the policy command's input.
#[derive(Clone, Debug)]
pub struct Caller {
    pub uid: u32,
    pub user: Option<String>,
}

impl ShareUsers {
    /// Whether `uid` is a shared user or in a shared group.
    pub fn authorize(&self, uid: u32, gid: u32, gids: &[u32]) -> bool {
        self.users.contains(&uid)
            || self.groups.contains(&gid)
            || gids.iter().any(|gid| self.groups.contains(gid))
    }
}

/// Resolve the mount-wide `--share-user` and `--share-group` lists.
pub fn parse_share_users(users: &[String], groups: &[String]) -> Result<ShareUsers> {
    Ok(ShareUsers {
        users: resolve_users(users)?,
        groups: resolve_groups(groups)?,
    })
}

#[cfg(unix)]
fn resolve_users(entries: &[String]) -> Result<BTreeSet<u32>> {
    let mut users = BTreeSet::new();
    for entry in entries {
        let user = match entry.parse::<u32>() {
            Ok(id) => nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(id)),
            Err(_) => nix::unistd::User::from_name(entry),
        }
        .with_context(|| format!("resolving --share-user {entry:?}"))?
        .with_context(|| format!("unknown user {entry:?}"))?;
        users.insert(user.uid.as_raw());
    }
    Ok(users)
}

#[cfg(not(unix))]
fn resolve_users(_entries: &[String]) -> Result<BTreeSet<u32>> {
    bail!("--share-user is not supported on this platform")
}

#[cfg(unix)]
fn resolve_groups(entries: &[String]) -> Result<BTreeSet<u32>> {
    let mut groups = BTreeSet::new();
    for entry in entries {
        let group = match entry.parse::<u32>() {
            Ok(id) => nix::unistd::Group::from_gid(nix::unistd::Gid::from_raw(id)),
            Err(_) => nix::unistd::Group::from_name(entry),
        }
        .with_context(|| format!("resolving --share-group {entry:?}"))?
        .with_context(|| format!("unknown group {entry:?}"))?;
        groups.insert(group.gid.as_raw());
    }
    Ok(groups)
}

#[cfg(not(unix))]
fn resolve_groups(_entries: &[String]) -> Result<BTreeSet<u32>> {
    bail!("--share-group is not supported on this platform")
}

#[cfg(unix)]
pub fn user_name(uid: u32) -> Option<String> {
    nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
        .ok()
        .flatten()
        .map(|user| user.name)
}

#[cfg(not(unix))]
pub fn user_name(_uid: u32) -> Option<String> {
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn shared_users_admit_only_those_listed() {
        let empty = parse_share_users(&[], &[]).unwrap();
        let owner = nix::unistd::geteuid().as_raw();
        assert!(!empty.authorize(0, u32::MAX, &[]));
        assert!(!empty.authorize(owner, u32::MAX, &[]));

        let other = nix::unistd::User::from_name("daemon")
            .unwrap()
            .unwrap()
            .uid
            .as_raw();
        let share = parse_share_users(&[other.to_string()], &[]).unwrap();
        assert!(share.authorize(other, u32::MAX, &[]));
        assert!(!share.authorize(other.saturating_add(1), u32::MAX, &[]));
    }

    #[test]
    fn shared_groups_admit_their_members() {
        let share = parse_share_users(&[], &["0".into()]).unwrap();
        let gid = 0;
        assert!(share.authorize(u32::MAX, gid, &[]));
        assert!(share.authorize(u32::MAX, u32::MAX, &[gid]));
        assert!(!share.authorize(u32::MAX, u32::MAX, &[]));
    }

    #[test]
    fn an_unknown_user_or_group_is_an_error() {
        let error = parse_share_users(&["no-such-user-oxmcp".into()], &[]).unwrap_err();
        assert!(format!("{error:#}").contains("unknown user"), "{error:#}");
        let error = parse_share_users(&[], &["no-such-group-oxmcp".into()]).unwrap_err();
        assert!(format!("{error:#}").contains("unknown group"), "{error:#}");
    }
}
