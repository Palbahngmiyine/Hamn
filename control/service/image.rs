//! The image of a definition: found, pulled or built, checked, and tagged for
//! this service. Knows no container and no lock. Used by apply only.
use super::{engine::Engine, spec::Source, store::Service};
use crate::{model::Result, stream::Events};
use tokio_util::sync::CancellationToken;

pub struct Chosen {
    pub id: String,
    pub user: String,
    /// Of the image; their contents go with a new container.
    pub volumes: Vec<String>,
}
/// `build`: `docker buildx build` as a child in its own group, with the texts
/// of failures as on macOS (stage `build`, output at most 50 lines and 16 KiB,
/// no secret). `reference`: the engine's, pulled when absent.
/// Cancel ends the child and its group within 5 s. `events`: progress.
pub async fn choose(
    _engine: &Engine,
    _service: Service<'_>,
    _source: &Source,
    _cancel: &CancellationToken,
    _events: Option<&Events>,
) -> Result<Chosen> {
    todo!()
}
/// For --dry-run: what `choose` would find, without a build or a pull.
pub async fn look(_engine: &Engine, _source: &Source) -> Result<Option<Chosen>> {
    todo!()
}
