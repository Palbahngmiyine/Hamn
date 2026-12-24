//! Gives the top folder of a new data volume the owner that the service runs
//! as (design 17.8), through the archive calls of the engine.
use super::engine::Engine;
use crate::model::Result;

/// The container exists and has never run. Nothing happens unless the folder
/// is empty and root's. Repeatable. `Err`: the owner is not what `user` says
/// afterwards, more than 40 links, or a user that the image does not know.
pub async fn settle(_engine: &Engine, _container: &str, _mount: &str, _user: &str) -> Result<()> {
    todo!()
}
/// The parent to send to and the tar with one folder entry. `None` for `/`.
fn entry(_resolved: &str, _uid: u64, _gid: u64) -> Option<(String, Vec<u8>)> {
    todo!()
}
