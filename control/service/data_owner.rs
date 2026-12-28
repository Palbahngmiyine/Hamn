//! Gives the top folder of a new data volume the owner that the service runs
//! as (design 17.8), through the archive calls of the engine.
//!
//! The engine is told to unpack a tar with this one folder over it. Whom
//! `USER` means, only the engine knows: it reads the files of the image. Two of
//! its ways are met here:
//!
//! - At a symbolic link, and at the folder itself, it answers 200 and leaves
//!   the volume as it is. So the tar goes to the parent of the resolved path,
//!   and a time in it proves that it arrived.
//! - With `userns-remap` it maps the numbers of a tar to those of its
//!   containers and those of `USER` not, which leaves an owner that no
//!   container can be. So there the numbers of `USER` are read back and sent
//!   once more in a tar.
use super::engine::{Engine, Fault};
use crate::model::{Failure, Result};

/// User and group.
type Owner = (u64, u64);

/// The container exists and has never run. `user` is its `USER`, and `root` is
/// `Info::root_owner`: `unsupportedOperation` for a user when it is not known.
///
/// Nothing happens unless the folder is empty and root's, or what an earlier
/// call left halfway: a volume in use keeps its owner. Repeatable. `Err`: the
/// owner is not what `user` says afterwards, more than 40 links, or a user that
/// the image does not know. `notFound`: the container has gone.
pub async fn settle(engine: &Engine, container: &str, mount: &str, user: &str, root: Option<Owner>) -> Result<()> {
    // Root, as a new folder is, and nobody can have left another halfway.
    if user.is_empty() && matches!(root, None | Some((0, 0))) {
        return Ok(());
    }
    let root = root.ok_or_else(|| {
        Failure::new(
            "unsupportedOperation",
            format!(
                "the Docker Engine runs with userns-remap and does not say whom it maps to, so user {user:?} of the image cannot be given the data folder {mount}"
            ),
        )
    })?;
    let volume = Volume { engine, container, folder: resolved(engine, container, mount).await? };
    let found = volume.look().await?;
    if !found.is_empty || (found.owner != root && found.changed != HALF) {
        return Ok(());
    }
    // The numbers of a tar are mapped at once, those of a user are not.
    let is_mapped_later = root != (0, 0) && !user.is_empty();
    let first = if is_mapped_later { HALF } else { DONE };
    volume.give((0, 0), !user.is_empty(), first).await?;
    let mut now = volume.look().await?;
    let mut wanted = if user.is_empty() { root } else { now.owner };
    if is_mapped_later && now.changed == first {
        wanted = (root.0.saturating_add(now.owner.0), root.1.saturating_add(now.owner.1));
        volume.give(now.owner, false, DONE).await?;
        now = volume.look().await?;
    }
    if now.owner == wanted && now.changed == DONE {
        return Ok(());
    }
    Err(failed(format!(
        "the engine did not give the data folder {mount} to user {user:?} of the image: it belongs to {}:{}",
        now.owner.0, now.owner.1
    )))
}

struct Volume<'a> {
    engine: &'a Engine,
    container: &'a str,
    /// Where it is mounted, without links.
    folder: String,
}
struct Folder {
    owner: Owner,
    /// Seconds since 1970.
    changed: u64,
    is_empty: bool,
}
/// The times that the folder gets with an owner. A service that writes into it
/// changes them.
pub const HALF: u64 = 1;
const DONE: u64 = 2;
/// More than the two entries that are read, with their longest names.
const HEAD_MAX: usize = 64 << 10;

impl Volume<'_> {
    async fn look(&self) -> Result<Folder> {
        let tar = self.engine.archive(self.container, &self.folder, HEAD_MAX).await.map_err(asking)?;
        folder(&tar).ok_or_else(|| failed(format!("cannot read the owner of the data folder {}", self.folder)))
    }
    async fn give(&self, owner: Owner, to_user: bool, time: u64) -> Result<()> {
        let (parent, tar) = entry(&self.folder, owner, time)
            .ok_or_else(|| failed(format!("{} cannot be a data folder", self.folder)))?;
        let given = self.engine.put_archive(self.container, &parent, tar, to_user).await;
        given.map_err(|fault| fault.failure("give the data folder to the user of the service"))
    }
}
fn asking(fault: Fault) -> Failure {
    fault.failure("look at the data folder")
}
fn failed(reason: String) -> Failure {
    Failure::new("operationFailed", reason)
}
async fn resolved(engine: &Engine, container: &str, mount: &str) -> Result<String> {
    let mut path = mount.to_owned();
    for _ in 0..=40 {
        match engine.link_target(container, &path).await.map_err(asking)? {
            Some(target) => path = target,
            None => return Ok(path),
        }
    }
    Err(failed(format!("the data folder {mount} is behind more than 40 links")))
}
/// Of an archive that may be cut. It is empty only when the whole of it was read
/// and has no second entry, also none that cannot be read.
fn folder(tar: &[u8]) -> Option<Folder> {
    let mut archive = tar::Archive::new(tar);
    let mut entries = archive.entries().ok()?;
    let first = entries.next()?.ok()?;
    let head = first.header();
    if !head.entry_type().is_dir() {
        return None;
    }
    let (owner, changed) = ((head.uid().ok()?, head.gid().ok()?), head.mtime().ok()?);
    drop(first);
    Some(Folder { owner, changed, is_empty: tar.len() < HEAD_MAX && entries.next().is_none() })
}
/// The parent to send to and the tar with one folder entry. `None` for `/`.
pub fn entry(resolved: &str, (uid, gid): Owner, time: u64) -> Option<(String, Vec<u8>)> {
    let (parent, name) = resolved.trim_end_matches('/').rsplit_once('/')?;
    let mut head = tar::Header::new_gnu();
    head.set_entry_type(tar::EntryType::Directory);
    head.set_mode(0o755);
    head.set_uid(uid);
    head.set_gid(gid);
    head.set_mtime(time);
    head.set_size(0);
    let mut tar = tar::Builder::new(Vec::new());
    tar.append_data(&mut head, format!("{name}/"), &[][..]).ok()?;
    let parent = if parent.is_empty() { "/" } else { parent };
    Some((parent.to_owned(), tar.into_inner().ok()?))
}

#[cfg(test)]
#[path = "data_owner_tests.rs"]
pub mod tests;
