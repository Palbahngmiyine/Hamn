//! The image of the connection helper (design 17.3): one static program of
//! the kit in this executable (`helper_kit`), as an image that a Docker Engine
//! loads, with the ID that the engine will give it.
//!
//! Contract:
//! - The executable is the only source. No argument, variable, file or
//!   registry selects another helper. A program whose digest differs from the
//!   list in the executable is never used.
//! - Equal programs give equal bytes and so equal IDs. An engine names an
//!   image by its content: with the `overlay2` store by the digest of its
//!   configuration, with the containerd store by that of its manifest. Both are
//!   computed here, and a helper is only ever started by one of them, never by
//!   a name, which anyone may give to another image.
//! - What the engine has already is not loaded again: the containerd store
//!   would keep a second, nameless entry of the same image.
use super::helper_kit::{Architecture, Manifest, check_program};
use crate::{
    docker::{confirmation_failure, failure, mutation_failure, unreached},
    model::{Failure, Result},
};
use bollard::{
    Docker, body_full,
    errors::Error,
    query_parameters::{ImportImageOptions, TagImageOptions},
};
use futures_util::TryStreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The program in the image; the containers' command line begins with it.
pub const PROGRAM: &str = "/hamn-helper";
/// Nobody that a service image is likely to know.
const USER: &str = "65532:65532";
/// Nothing in the image tells when it was made.
const CREATED: &str = "1970-01-01T00:00:00Z";
const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";

/// The kit as build.rs embeds it.
struct Kit<'a> {
    manifest: &'a [u8],
    /// In the order of [`Architecture::ALL`].
    programs: [&'a [u8]; 2],
}

#[cfg(helper_kit)]
static EMBEDDED: Option<Kit<'static>> = Some(Kit {
    manifest: include_bytes!(concat!(env!("OUT_DIR"), "/helper-kit/manifest")),
    programs: [
        include_bytes!(concat!(env!("OUT_DIR"), "/helper-kit/amd64")),
        include_bytes!(concat!(env!("OUT_DIR"), "/helper-kit/arm64")),
    ],
});
/// A macOS build, whose services are VMs, or one without `HAMN_HELPER_KIT_DIR`.
#[cfg(not(helper_kit))]
static EMBEDDED: Option<Kit<'static>> = None;

/// The architecture an engine names in `Arch` of `/version` or
/// `Architecture` of `/info`; `None` for one that the kit does not have.
pub fn architecture(engine: &str) -> Option<Architecture> {
    match engine {
        "amd64" | "x86_64" => Some(Architecture::Amd64),
        "arm64" | "aarch64" => Some(Architecture::Arm64),
        _ => None,
    }
}

/// The helper of this executable for `architecture`. Fails with
/// `helperUnavailable` in a build without a kit, or when the kit is damaged.
/// Reads no file and asks no engine, so it can refuse before anything starts.
pub fn embedded(architecture: Architecture) -> Result<HelperImage> {
    from_kit(EMBEDDED.as_ref(), architecture).map_err(|reason| Failure::new("helperUnavailable", reason))
}

/// The image of a program that no kernel runs, for the tests with a fake
/// engine in a build without a kit.
#[cfg(all(test, not(helper_kit)))]
pub fn fixture(architecture: Architecture) -> HelperImage {
    HelperImage::new(architecture, &super::helper_kit::fixture::program(architecture))
}

fn from_kit(kit: Option<&Kit>, architecture: Architecture) -> std::result::Result<HelperImage, String> {
    let kit = kit.ok_or(
        "this hamn was built without the connection helper, so it cannot run services here; use a released Hamn",
    )?;
    let program = kit.programs[architecture as usize];
    let damaged =
        |reason: String| format!("the connection helper in this hamn executable is damaged ({reason}); reinstall Hamn");
    let manifest = Manifest::parse(kit.manifest).map_err(damaged)?;
    let member = manifest.member(architecture);
    if program.len() as u64 != member.size || sha256(program) != member.sha256 {
        return Err(damaged(format!("helper kit {} does not match its manifest", architecture.name())));
    }
    check_program(architecture, program).map_err(damaged)?;
    Ok(HelperImage::new(architecture, program))
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// One part of an image, which others name by its digest.
struct Blob {
    digest: String,
    bytes: Vec<u8>,
}

impl Blob {
    fn new(bytes: Vec<u8>) -> Self {
        Blob { digest: sha256(&bytes), bytes }
    }

    fn json(value: &Value) -> Self {
        // A string and a number at most, so it cannot fail.
        Blob::new(serde_json::to_vec(value).expect("JSON of an image"))
    }

    fn id(&self) -> String {
        format!("sha256:{}", self.digest)
    }

    fn path(&self) -> String {
        format!("blobs/sha256/{}", self.digest)
    }

    /// How an OCI document refers to it.
    fn descriptor(&self, media_type: &str) -> Value {
        json!({"mediaType": media_type, "digest": self.id(), "size": self.bytes.len()})
    }
}

/// An image of one file, made in memory; about the size of the program.
pub struct HelperImage {
    architecture: Architecture,
    layer: Blob,
    config: Blob,
    manifest: Blob,
}

impl HelperImage {
    fn new(architecture: Architecture, program: &[u8]) -> Self {
        let layer = Blob::new(archive(&[(PROGRAM.trim_start_matches('/'), program, 0o555)]));
        let config = Blob::json(&json!({
            "architecture": architecture.name(),
            "os": "linux",
            "created": CREATED,
            "config": {"Entrypoint": [PROGRAM], "User": USER},
            "rootfs": {"type": "layers", "diff_ids": [layer.id()]},
            "history": [{"created": CREATED, "created_by": "hamn"}],
        }));
        let manifest = Blob::json(&json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST_TYPE,
            "config": config.descriptor("application/vnd.oci.image.config.v1+json"),
            "layers": [layer.descriptor("application/vnd.oci.image.layer.v1.tar")],
        }));
        HelperImage { architecture, layer, config, manifest }
    }

    /// The IDs an engine may give it: of the containerd store, which new
    /// installations have, and of `overlay2`.
    pub fn ids(&self) -> [String; 2] {
        [self.manifest.id(), self.config.id()]
    }

    /// Changes with the content, so that a new Hamn does not take the name of
    /// the image that an older one still uses.
    pub fn tag(&self) -> &str {
        &self.manifest.digest[..12]
    }

    /// What `docker load` takes, with the name `repository:tag()`. It has the
    /// older `manifest.json` and an OCI layout over the same parts: with one
    /// of them alone, one of the two stores refuses it or gives another ID.
    /// `repository` is one or more lowercase parts with `/` between them, and
    /// has no registry in front.
    pub fn tar(&self, repository: &str) -> Vec<u8> {
        let name = format!("{repository}:{}", self.tag());
        let library = if repository.contains('/') { "" } else { "library/" };
        let mut listed = self.manifest.descriptor(MANIFEST_TYPE);
        listed["platform"] = json!({"architecture": self.architecture.name(), "os": "linux"});
        listed["annotations"] = json!({
            "io.containerd.image.name": format!("docker.io/{library}{name}"),
            "org.opencontainers.image.ref.name": self.tag(),
        });
        let index = Blob::json(&json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [listed],
        }));
        let older = Blob::json(&json!([
            {"Config": self.config.path(), "RepoTags": [name], "Layers": [self.layer.path()]}
        ]));
        let layout = Blob::json(&json!({"imageLayoutVersion": "1.0.0"}));
        archive(&[
            (&self.config.path(), &self.config.bytes, 0o444),
            (&self.layer.path(), &self.layer.bytes, 0o444),
            (&self.manifest.path(), &self.manifest.bytes, 0o444),
            ("index.json", &index.bytes, 0o444),
            ("oci-layout", &layout.bytes, 0o444),
            ("manifest.json", &older.bytes, 0o444),
        ])
    }

    /// Makes sure that the engine has this image under the name
    /// `repository:tag()` and returns the ID to start containers from. Loads it
    /// only when the engine has it under neither ID; one that is there without
    /// the name, as after `docker rmi` or from another home, gets the name. The
    /// other home can take its own away before that, and the image with it.
    ///
    /// Two processes that find it missing at the same time both load it: the
    /// ID is right all the same, and the containerd store keeps one nameless
    /// entry. The caller holds a lock when it wants none.
    ///
    /// Fails as `crate::docker` does: `dockerUnreachable` when a request was
    /// never sent, without the endpoint, which only the caller knows;
    /// `outcomeUnknown` when the engine may have the image now.
    pub async fn ensure(&self, docker: &Docker, repository: &str) -> Result<String> {
        if let Some((id, names)) = self.find(docker, before_sending).await? {
            if names.contains(&format!("{repository}:{}", self.tag())) {
                return Ok(id);
            }
            let options = TagImageOptions { repo: Some(repository.into()), tag: Some(self.tag().into()) };
            match docker.tag_image(&id, Some(options)).await {
                Ok(()) => return Ok(id),
                Err(Error::DockerResponseServerError { status_code: 404, .. }) => {}
                Err(error) => return Err(sending(error)),
            }
        }
        docker
            .import_image(ImportImageOptions::default(), body_full(self.tar(repository).into()), None)
            .try_collect::<Vec<_>>()
            .await
            .map_err(sending)?;
        match self.find(docker, confirmation_failure).await? {
            Some((id, _)) => Ok(id),
            None => Err(Failure::new(
                "engineError",
                "the Docker Engine loaded the image of the connection helper, but has it under neither ID that its content gives",
            )),
        }
    }

    /// The ID and the names of this image in the engine.
    async fn find(&self, docker: &Docker, failed: fn(Error) -> Failure) -> Result<Option<(String, Vec<String>)>> {
        for id in self.ids() {
            match docker.inspect_image(&id).await {
                // An engine may find it by the digest of a part of it, too.
                Ok(image) if image.id.as_ref().is_some_and(|found| self.ids().contains(found)) => {
                    return Ok(Some((image.id.unwrap_or(id), image.repo_tags.unwrap_or_default())));
                }
                Ok(_) | Err(Error::DockerResponseServerError { status_code: 404, .. }) => {}
                Err(error) => return Err(failed(error)),
            }
        }
        Ok(None)
    }
}

/// The failure of a read before anything was changed.
fn before_sending(error: Error) -> Failure {
    never_sent(&error).unwrap_or_else(|| failure(error))
}

/// The failure of a request that changes the engine.
fn sending(error: Error) -> Failure {
    never_sent(&error).unwrap_or_else(|| mutation_failure(error))
}

fn never_sent(error: &Error) -> Option<Failure> {
    let cause = unreached(error)?;
    Some(Failure::new("dockerUnreachable", format!("cannot reach the Docker Engine: {cause}")))
}

/// A tar of regular files of root, without anything that differs between two
/// runs.
fn archive(files: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let mut archive = tar::Builder::new(Vec::new());
    for (path, bytes, mode) in files {
        let mut header = tar::Header::new_ustar();
        header.set_size(bytes.len() as u64);
        header.set_mode(*mode);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        // Short names, and memory to write to.
        archive.append_data(&mut header, path, *bytes).expect("a tar in memory");
    }
    archive.into_inner().expect("a tar in memory")
}

#[cfg(test)]
#[path = "helper_image_tests.rs"]
mod tests;
