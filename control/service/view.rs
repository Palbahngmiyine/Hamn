//! What `vm status` and `vm list` say, in the members of macOS. Reads records,
//! the opener and, only when something is on, the engine. Changes nothing but
//! what requirement 5.6 has `vm list` remove. Safe to drop at every await.
use super::{address::Openers, engine::Engines, store::Store, switch::Started, wake::Context};
use crate::model::Result;
use serde_json::Value;
use std::sync::Arc;

/// Within 3 s; what did not answer is `unknown` with a reason. Also of a
/// service whose records are damaged or of another home (`Service::recorded`).
/// `started`: adds `startedTargets` and `warnings` of a `vm start`.
pub async fn status(_context: &Context, _openers: &Openers, _started: Option<&Started>) -> Result<Value> {
    todo!()
}
/// One look at the engines for all rows. No service: an empty array, and no
/// file or directory is made.
pub async fn list(_store: &Arc<Store>, _engines: &Engines, _openers: &Openers) -> Result<Value> {
    todo!()
}
