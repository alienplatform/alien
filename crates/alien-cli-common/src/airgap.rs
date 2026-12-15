//! Air-gapped bundles: a deployment target and everything it needs, as one
//! file an operator carries into an environment with no network path to the
//! manager.
//!
//! A bundle is an uncompressed tar (image layers are already compressed):
//!
//! ```text
//! manifest.json      what the bundle is, and the sha256 of every other file
//! target.json        the target sync would deliver (release stack + config)
//! chart/<name>.tgz   the Helm chart that installs the Operator
//! oci/               OCI image layout: every image in the target and every
//!                    image the chart runs (the Operator, its cleanup hooks)
//! tools/             optional `alien-deploy` builds for the site
//! ```
//!
//! `alien-deploy sync` writes it on the online side and, inside the site, verifies it,
//! pushes the images to the environment's registry by digest and points the
//! target at them.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
};

use alien_error::{AlienError, AlienErrorData, Context, ContextError, IntoAlienError};
use oci_client::{
    client::{Client as OciClient, ClientConfig, ClientProtocol},
    errors::{OciDistributionError, OciErrorCode},
    manifest::{
        IMAGE_MANIFEST_LIST_MEDIA_TYPE, IMAGE_MANIFEST_MEDIA_TYPE, OCI_IMAGE_INDEX_MEDIA_TYPE,
        OCI_IMAGE_MEDIA_TYPE,
    },
    secrets::RegistryAuth,
    Reference,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt as _;

/// Errors while writing or applying a bundle.
#[derive(Debug, Clone, AlienErrorData, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorData {
    /// The destination filesystem has no room for the bundle.
    #[error(
        code = "DISK_FULL",
        message = "No space left at {path} ({available_space} available). Free space or move the transfer folder to a larger filesystem, then run sync again.",
        retryable = "false",
        internal = "false"
    )]
    DiskFull {
        path: String,
        available_space: String,
    },

    /// The bundle file is unreadable, incomplete, or fails its checksums.
    #[error(
        code = "AIRGAP_BUNDLE_INVALID",
        message = "Bundle is not valid: {message}",
        retryable = "false",
        internal = "false"
    )]
    BundleInvalid { message: String },

    /// Copying an image to or from a registry failed.
    #[error(
        code = "AIRGAP_IMAGE_COPY_FAILED",
        message = "Copying image '{image}' failed: {message}",
        retryable = "true",
        internal = "false"
    )]
    ImageCopyFailed { image: String, message: String },

    /// Reading or writing bundle files failed.
    #[error(
        code = "AIRGAP_FILE_FAILED",
        message = "Bundle file operation failed: {message}",
        retryable = "false",
        internal = "false"
    )]
    FileFailed { message: String },
}

pub type Result<T> = alien_error::Result<T, ErrorData>;

/// Current bundle format.
pub const FORMAT_VERSION: u32 = 1;

pub const MANIFEST_FILE: &str = "manifest.json";
/// The manager's signature over `manifest.json`.
pub const SIGNATURE_FILE: &str = "manifest.sig";
pub const TARGET_FILE: &str = "target.json";
pub const OCI_DIR: &str = "oci";
pub const CHART_DIR: &str = "chart";

const MANIFEST_MEDIA_TYPES: [&str; 4] = [
    OCI_IMAGE_INDEX_MEDIA_TYPE,
    IMAGE_MANIFEST_LIST_MEDIA_TYPE,
    OCI_IMAGE_MEDIA_TYPE,
    IMAGE_MANIFEST_MEDIA_TYPE,
];

/// `manifest.json`: what the bundle carries.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleManifest {
    pub format_version: u32,
    pub deployment_id: String,
    pub deployment_name: String,
    pub release_id: String,
    /// Higher bundles replace lower ones; the Operator ignores older ones.
    pub sequence: u64,
    pub created_at: String,
    /// Chart release name and namespace default.
    pub stack_id: String,
    pub images: Vec<BundleImage>,
    /// Images the chart runs, by the Helm values key that names them (e.g.
    /// `runtime.image`), as `images` sources.
    pub chart_images: BTreeMap<String, String>,
    /// Chart archive path inside the bundle.
    pub chart: String,
    /// sha256 of every other file in the bundle, by path.
    pub files: BTreeMap<String, String>,
    /// Image blobs left out because the site reported having them. Import
    /// skips them; the site's registry must still hold them.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub omitted_blobs: BTreeSet<String>,
    /// Highest telemetry batch the vendor has received from the site. The
    /// Operator frees everything up to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry_ack: Option<i64>,
    /// Accepted deletion intent. Old bundles retain data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletion_policy: Option<alien_core::DeletionPolicy>,
}

/// One image in the bundle's OCI layout.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleImage {
    /// Reference as the target (or chart) names it.
    pub source: String,
    /// Repository path without the registry host, e.g. `artifacts/default`.
    pub repository: String,
    /// Tag of `source`, when it has one.
    pub tag: Option<String>,
    /// Digest of the top-level manifest.
    pub digest: String,
    pub media_type: String,
}

/// How to reach a registry.
#[derive(Debug, Clone)]
pub struct RegistryAccess {
    pub auth: RegistryAuth,
    /// Plain HTTP (a private registry without TLS).
    pub insecure: bool,
}

fn client(access: &RegistryAccess) -> OciClient {
    client_with(access, false)
}

fn client_with(access: &RegistryAccess, monolithic_push: bool) -> OciClient {
    OciClient::new(ClientConfig {
        protocol: if access.insecure {
            ClientProtocol::Http
        } else {
            ClientProtocol::Https
        },
        use_monolithic_push: monolithic_push,
        ..Default::default()
    })
}

/// Artifact Registry answers the first chunk of a chunked upload with a location that refuses
/// the next chunk (405), so a layer over one chunk (8 MiB) cannot be pushed in pieces. It takes a
/// blob in a single request.
fn pushes_monolithically(host: &str) -> bool {
    host.ends_with("-docker.pkg.dev")
}

fn copy_failed(image: &str, message: impl Into<String>) -> ErrorData {
    ErrorData::ImageCopyFailed {
        image: image.to_string(),
        message: message.into(),
    }
}

fn file_failed(message: impl Into<String>) -> ErrorData {
    ErrorData::FileFailed {
        message: message.into(),
    }
}

/// Preserve disk-full details before converting an IO error to a generic source.
pub fn file_error(path: &Path, error: std::io::Error) -> AlienError<ErrorData> {
    let data = if error.kind() == std::io::ErrorKind::StorageFull {
        // A failed mkdir may name a path that does not exist yet.
        let available_space = path
            .ancestors()
            .find_map(|parent| fs2::available_space(parent).ok())
            .map(|bytes| format!("{bytes} bytes"))
            .unwrap_or_else(|| "free space unknown".to_string());
        ErrorData::DiskFull {
            path: path.display().to_string(),
            available_space,
        }
    } else {
        file_failed(format!("accessing {}", path.display()))
    };
    AlienError::from_std(&error).context(data)
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn blob_path(layout: &Path, digest: &str) -> Result<PathBuf> {
    let hex = digest.strip_prefix("sha256:").ok_or_else(|| {
        AlienError::new(ErrorData::BundleInvalid {
            message: format!("unsupported digest '{digest}'"),
        })
    })?;
    Ok(layout.join("blobs").join("sha256").join(hex))
}

fn media_type_of(manifest: &[u8]) -> String {
    let value: serde_json::Value = serde_json::from_slice(manifest).unwrap_or_default();
    match value.get("mediaType").and_then(|m| m.as_str()) {
        Some(media_type) => media_type.to_string(),
        None if value.get("manifests").is_some() => OCI_IMAGE_INDEX_MEDIA_TYPE.to_string(),
        None => OCI_IMAGE_MEDIA_TYPE.to_string(),
    }
}

/// Digests a manifest refers to: child manifests (for an index) or config
/// and layers (for an image).
fn referenced(manifest: &[u8]) -> (Vec<String>, Vec<String>) {
    let value: serde_json::Value = serde_json::from_slice(manifest).unwrap_or_default();
    let digests = |key: &str| -> Vec<String> {
        value
            .get(key)
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("digest")?.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let children = digests("manifests");
    let mut blobs = digests("layers");
    if let Some(config) = value
        .get("config")
        .and_then(|c| c.get("digest"))
        .and_then(|d| d.as_str())
    {
        blobs.push(config.to_string());
    }
    (children, blobs)
}

/// Copy `images`, each pulled with its own registry access, into an OCI image
/// layout at `layout`. A blob is left out (and returned) when `skip_blobs`
/// holds its [`inventory_key`] for the image's repository.
pub async fn export_images(
    layout: &Path,
    images: &[(String, RegistryAccess)],
    skip_blobs: &BTreeSet<String>,
) -> Result<(Vec<BundleImage>, BTreeSet<String>)> {
    export_images_for_architecture(layout, images, skip_blobs, None).await
}

/// Export a unique Linux manifest for a known, uniform site architecture.
/// Retain the full index for multiple matching variants or an unknown architecture.
pub async fn export_images_for_architecture(
    layout: &Path,
    images: &[(String, RegistryAccess)],
    skip_blobs: &BTreeSet<String>,
    architecture: Option<&str>,
) -> Result<(Vec<BundleImage>, BTreeSet<String>)> {
    let mut omitted = BTreeSet::new();
    tokio::fs::create_dir_all(layout.join("blobs").join("sha256"))
        .await
        .map_err(|error| file_error(layout, error))?;
    let mut exported = Vec::new();
    let mut index_entries = Vec::new();

    for (image, access) in images {
        let client = client(access);
        let reference: Reference = image
            .parse()
            .into_alien_error()
            .context(copy_failed(image, "not a valid image reference"))?;
        let (mut manifest, mut digest) = client
            .pull_manifest_raw(&reference, &access.auth, &MANIFEST_MEDIA_TYPES)
            .await
            .into_alien_error()
            .context(copy_failed(image, "pulling the manifest"))?;
        if let Some(architecture) = architecture {
            if let Some(child) = architecture_manifest(&manifest, architecture, image)? {
                let child_ref = Reference::with_digest(
                    reference.registry().to_string(),
                    reference.repository().to_string(),
                    child,
                );
                (manifest, digest) = client
                    .pull_manifest_raw(&child_ref, &access.auth, &MANIFEST_MEDIA_TYPES)
                    .await
                    .into_alien_error()
                    .context(copy_failed(image, format!("pulling linux/{architecture}")))?;
            }
        }
        let media_type = media_type_of(&manifest);
        write_manifest_tree(
            &client,
            &reference,
            &access.auth,
            layout,
            &manifest,
            &digest,
            skip_blobs,
            &mut omitted,
        )
        .await?;

        index_entries.push(serde_json::json!({
            "mediaType": media_type,
            "digest": digest,
            "size": manifest.len(),
            "annotations": { "org.opencontainers.image.ref.name": image },
        }));
        exported.push(BundleImage {
            source: image.clone(),
            repository: reference.repository().to_string(),
            tag: reference.tag().map(str::to_string),
            digest,
            media_type,
        });
    }

    let index = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": OCI_IMAGE_INDEX_MEDIA_TYPE,
        "manifests": index_entries,
    });
    write_json(&layout.join("index.json"), &index).await?;
    write_json(
        &layout.join("oci-layout"),
        &serde_json::json!({ "imageLayoutVersion": "1.0.0" }),
    )
    .await?;
    Ok((exported, omitted))
}

/// Select a unique matching image, preserving the full index when variants
/// need runtime selection. Never substitute another architecture.
fn architecture_manifest(
    manifest: &[u8],
    architecture: &str,
    image: &str,
) -> Result<Option<String>> {
    let value: serde_json::Value = serde_json::from_slice(manifest)
        .into_alien_error()
        .context(copy_failed(image, "decoding the image manifest"))?;
    let Some(children) = value.get("manifests").and_then(|value| value.as_array()) else {
        return Ok(None);
    };
    let mut matching = children.iter().filter(|child| {
        child["platform"]["os"] == "linux" && child["platform"]["architecture"] == architecture
    });
    let child = matching.next().ok_or_else(|| {
        AlienError::new(copy_failed(
            image,
            format!("no linux/{architecture} image in the index"),
        ))
    })?;
    if matching.next().is_some() {
        return Ok(None);
    }
    child["digest"]
        .as_str()
        .map(|digest| Some(digest.to_string()))
        .ok_or_else(|| AlienError::new(copy_failed(image, "selected image has no digest")))
}

async fn pull_blob_to_file(
    client: &OciClient,
    reference: &Reference,
    digest: &str,
    path: &Path,
) -> Result<()> {
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|error| file_error(path, error))?;
    client
        .pull_blob(reference, digest, &mut file)
        .await
        .map_err(|error| match error {
            OciDistributionError::IoError(error) => file_error(path, error),
            error => AlienError::from_std(&error).context(copy_failed(
                &reference.whole(),
                format!("pulling blob {digest}"),
            )),
        })?;
    // Tokio file writes may still be pending when the registry stream ends.
    file.flush()
        .await
        .map_err(|error| file_error(path, error))?;
    file.sync_all()
        .await
        .map_err(|error| file_error(path, error))?;
    Ok(())
}

/// Store a manifest, and everything it references, as blobs.
async fn write_manifest_tree(
    client: &OciClient,
    reference: &Reference,
    auth: &RegistryAuth,
    layout: &Path,
    manifest: &[u8],
    digest: &str,
    skip_blobs: &BTreeSet<String>,
    omitted: &mut BTreeSet<String>,
) -> Result<()> {
    let image = reference.whole();
    if format!("sha256:{}", sha256_hex(manifest)) != digest {
        return Err(AlienError::new(copy_failed(
            &image,
            "manifest does not match its digest",
        )));
    }
    tokio::fs::write(blob_path(layout, digest)?, manifest)
        .await
        .map_err(|error| file_error(layout, error))?;

    let (children, blobs) = referenced(manifest);
    for child in children {
        let child_ref = Reference::with_digest(
            reference.registry().to_string(),
            reference.repository().to_string(),
            child.clone(),
        );
        let (child_manifest, child_digest) = client
            .pull_manifest_raw(&child_ref, auth, &MANIFEST_MEDIA_TYPES)
            .await
            .into_alien_error()
            .context(copy_failed(&image, format!("pulling manifest {child}")))?;
        Box::pin(write_manifest_tree(
            client,
            &child_ref,
            auth,
            layout,
            &child_manifest,
            &child_digest,
            skip_blobs,
            omitted,
        ))
        .await?;
    }
    for blob in blobs {
        if skip_blobs.contains(&inventory_key(reference.repository(), &blob)) {
            omitted.insert(blob);
            continue;
        }
        let path = blob_path(layout, &blob)?;
        if tokio::fs::try_exists(&path).await.unwrap_or(false) {
            continue;
        }
        pull_blob_to_file(client, reference, &blob, &path).await?;
        let bytes = tokio::fs::read(&path)
            .await
            .into_alien_error()
            .context(file_failed("reading a blob back"))?;
        if format!("sha256:{}", sha256_hex(&bytes)) != blob {
            return Err(AlienError::new(copy_failed(
                &image,
                format!("blob {blob} does not match its digest"),
            )));
        }
    }
    Ok(())
}

/// Push every image in the OCI layout at `layout` to `registry_prefix`
/// (`host[:port]/optional/path`), by digest. Returns the new reference for
/// each source reference: `<registry_prefix>/<repository>@<digest>`.
pub async fn import_images(
    layout: &Path,
    images: &[BundleImage],
    registry_prefix: &str,
    access: &RegistryAccess,
) -> Result<HashMap<String, String>> {
    let prefix_host = registry_prefix.split('/').next().unwrap_or(registry_prefix);
    let client = client_with(access, pushes_monolithically(prefix_host));
    for image in images {
        let (host, repository) = site_repository(registry_prefix, image);
        let target = Reference::with_tag(
            host,
            repository,
            image.tag.clone().unwrap_or_else(|| "latest".to_string()),
        );
        client
            .store_auth_if_needed(target.resolve_registry(), &access.auth)
            .await;
        let by_digest = Reference::with_digest(
            target.registry().to_string(),
            target.repository().to_string(),
            image.digest.clone(),
        );
        match client.fetch_manifest_digest(&by_digest, &access.auth).await {
            Ok(digest) if digest == image.digest => continue,
            Ok(_) => {
                return Err(AlienError::new(copy_failed(
                    &image.source,
                    "registry returned a different manifest digest",
                )));
            }
            // A registry may hide an absent repository behind an auth response.
            // Try the authorized push; a real permission failure still propagates.
            Err(OciDistributionError::ServerError {
                code: 401 | 403 | 404,
                ..
            })
            | Err(OciDistributionError::UnauthorizedError { .. }) => {}
            Err(OciDistributionError::RegistryError { envelope, .. })
                if !envelope.errors.is_empty()
                    && envelope.errors.iter().all(|error| {
                        matches!(
                            error.code,
                            OciErrorCode::ManifestUnknown
                                | OciErrorCode::NameUnknown
                                | OciErrorCode::Unauthorized
                                | OciErrorCode::Denied
                        )
                    }) => {}
            Err(error) => {
                return Err(error).into_alien_error().context(copy_failed(
                    &image.source,
                    "checking the destination manifest",
                ));
            }
        }
        push_manifest_tree(&client, &target, layout, &image.digest, true).await?;
    }
    Ok(site_references(images, registry_prefix))
}

/// Registry host and repository an image is pushed to under
/// `registry_prefix` (`host[/path]`).
fn site_repository(registry_prefix: &str, image: &BundleImage) -> (String, String) {
    alien_core::image_rewrite::site_repository(registry_prefix, &image.repository)
}

/// Where each image lives once imported under `registry_prefix`, pinned by
/// digest, keyed by the reference the target names it with.
pub fn site_references(images: &[BundleImage], registry_prefix: &str) -> HashMap<String, String> {
    images
        .iter()
        .map(|image| {
            let (host, repository) = site_repository(registry_prefix, image);
            (
                image.source.clone(),
                format!("{host}/{repository}@{}", image.digest),
            )
        })
        .collect()
}

async fn push_manifest_tree(
    client: &OciClient,
    target: &Reference,
    layout: &Path,
    digest: &str,
    tag_it: bool,
) -> Result<()> {
    let image = target.whole();
    let manifest = tokio::fs::read(blob_path(layout, digest)?)
        .await
        .into_alien_error()
        .context(ErrorData::BundleInvalid {
            message: format!("missing manifest {digest}"),
        })?;
    let (children, blobs) = referenced(&manifest);
    let by_digest = Reference::with_digest(
        target.registry().to_string(),
        target.repository().to_string(),
        digest.to_string(),
    );
    for child in children {
        Box::pin(push_manifest_tree(
            client, &by_digest, layout, &child, false,
        ))
        .await?;
    }
    for blob in blobs {
        let path = blob_path(layout, &blob)?;
        // A delta bundle leaves out blobs the site already has.
        if !tokio::fs::try_exists(&path).await.unwrap_or(false) {
            continue;
        }
        let bytes =
            tokio::fs::read(&path)
                .await
                .into_alien_error()
                .context(ErrorData::BundleInvalid {
                    message: format!("unreadable blob {blob}"),
                })?;
        client
            .push_blob(&by_digest, &bytes, &blob)
            .await
            .into_alien_error()
            .context(copy_failed(&image, format!("pushing blob {blob}")))?;
    }
    let content_type = media_type_of(&manifest)
        .parse()
        .into_alien_error()
        .context(copy_failed(&image, "invalid manifest media type"))?;
    // Some registries omit Location after a successful upload. The OCI client
    // handles that response for tags, so give child manifests a content-based tag.
    let child_tag = Reference::with_tag(
        target.registry().to_string(),
        target.repository().to_string(),
        digest.replace(':', "-"),
    );
    let destination = if tag_it { target } else { &child_tag };
    client
        .push_manifest_raw(destination, manifest, content_type)
        .await
        .into_alien_error()
        .context(copy_failed(
            &image,
            "pushing the manifest (if the registry is missing layers this bundle left out, download the update again on the online machine with sync --full)",
        ))?;
    Ok(())
}

/// How the inventory names a blob: `<repository>@<digest>`. Registries keep
/// blobs per repository, so a layer pushed under one image's repository can't
/// be referenced from another's.
pub fn inventory_key(repository: &str, digest: &str) -> String {
    format!("{repository}@{digest}")
}

/// Every blob the bundle's images reference, whether carried or left out,
/// keyed by the image's repository ([`inventory_key`]): what the site's
/// registry holds once the bundle is installed.
pub async fn blob_inventory(layout: &Path, images: &[BundleImage]) -> Result<BTreeSet<String>> {
    let mut inventory = BTreeSet::new();
    for image in images {
        let mut pending = vec![image.digest.clone()];
        while let Some(digest) = pending.pop() {
            let manifest = tokio::fs::read(blob_path(layout, &digest)?)
                .await
                .into_alien_error()
                .context(ErrorData::BundleInvalid {
                    message: format!("missing manifest {digest}"),
                })?;
            let (children, blobs) = referenced(&manifest);
            pending.extend(children);
            inventory.extend(
                std::iter::once(digest)
                    .chain(blobs)
                    .map(|blob| inventory_key(&image.repository, &blob)),
            );
        }
    }
    Ok(inventory)
}

const HELM_CHART_MEDIA_TYPE: &str = "application/vnd.cncf.helm.chart.content.v1.tar+gzip";

/// Download the Helm chart at `reference` (`registry/repository:version`)
/// into `<dir>/chart/`, returning its path relative to `dir`.
pub async fn pull_chart(dir: &Path, reference: &str, access: &RegistryAccess) -> Result<String> {
    let parsed: Reference = reference
        .trim_start_matches("oci://")
        .parse()
        .into_alien_error()
        .context(copy_failed(reference, "not a valid chart reference"))?;
    let client = client(access);
    let (manifest, _) = client
        .pull_manifest_raw(&parsed, &access.auth, &[OCI_IMAGE_MEDIA_TYPE])
        .await
        .into_alien_error()
        .context(copy_failed(reference, "pulling the chart manifest"))?;
    let manifest: serde_json::Value = serde_json::from_slice(&manifest)
        .into_alien_error()
        .context(copy_failed(reference, "parsing the chart manifest"))?;
    let layer = manifest["layers"]
        .as_array()
        .and_then(|layers| {
            layers
                .iter()
                .find(|layer| layer["mediaType"] == HELM_CHART_MEDIA_TYPE)
        })
        .and_then(|layer| layer["digest"].as_str())
        .ok_or_else(|| AlienError::new(copy_failed(reference, "not a Helm chart")))?
        .to_string();
    let name = parsed
        .repository()
        .rsplit('/')
        .next()
        .unwrap_or("chart")
        .to_string();
    let version = parsed.tag().unwrap_or("latest");
    tokio::fs::create_dir_all(dir.join(CHART_DIR))
        .await
        .map_err(|error| file_error(dir, error))?;
    let file = format!("{CHART_DIR}/{name}-{version}.tgz");
    pull_blob_to_file(&client, &parsed, &layer, &dir.join(&file)).await?;
    Ok(file)
}

fn merge_chart_values(values: &mut serde_yaml::Value, overrides: &serde_yaml::Value) {
    if let (Some(values), Some(overrides)) = (values.as_mapping_mut(), overrides.as_mapping()) {
        for (key, value) in overrides {
            merge_chart_values(
                values.entry(key.clone()).or_insert(serde_yaml::Value::Null),
                value,
            );
        }
    } else {
        *values = overrides.clone();
    }
}

/// Helm values that name an image the chart runs itself. Each holds
/// `repository` and `tag`.
pub const CHART_IMAGE_VALUES: [&str; 2] = ["runtime.image", "runtime.cleanup.onUninstall.image"];

/// Key prefix of images a chart's templates run but no `repository`/`tag`
/// values name: the sandbox network probe and the metrics server. They are
/// bundled so the site's mirror holds them; install passes the exact bundled
/// reference (`sandbox.cniProbeImage`, `clusterBootstrap.metricsServer.image`).
pub const TEMPLATE_IMAGE_PREFIX: &str = "template.";

/// The images a packaged chart runs by default, by values key, as
/// `repository:tag` references. The Operator (`runtime.image`) must be
/// there. Images only the templates name are keyed `template.*`.
pub fn chart_images(
    chart: &Path,
    target: &serde_json::Value,
    overrides: &[serde_yaml::Value],
) -> Result<BTreeMap<String, String>> {
    let file = std::fs::File::open(chart)
        .into_alien_error()
        .context(file_failed(format!("opening {}", chart.display())))?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let mut values = None;
    let mut sandbox_probe = None;
    for entry in archive
        .entries()
        .into_alien_error()
        .context(invalid("the chart is not a readable archive"))?
    {
        let mut entry = entry
            .into_alien_error()
            .context(invalid("the chart is not a readable archive"))?;
        let path = entry
            .path()
            .into_alien_error()
            .context(invalid("the chart has an unreadable path"))?
            .into_owned();
        // `<chart>/values.yaml`, not a subchart's.
        if path.components().count() == 2 && path.ends_with("values.yaml") {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut entry, &mut text)
                .into_alien_error()
                .context(invalid("the chart's values.yaml is unreadable"))?;
            values = Some(text);
        } else if path.components().count() == 3
            && path.ends_with("templates/sandbox-cni-probe.yaml")
        {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut entry, &mut text)
                .into_alien_error()
                .context(invalid("the chart's sandbox probe is unreadable"))?;
            sandbox_probe = Some(text);
        }
    }
    // Helm permits charts without defaults; installation values still apply.
    let mut values: serde_yaml::Value =
        serde_yaml::from_str(&values.unwrap_or_else(|| "{}".to_string()))
            .into_alien_error()
            .context(invalid("the chart's values.yaml is not valid YAML"))?;

    for override_values in overrides {
        merge_chart_values(&mut values, override_values);
    }

    let mut images = BTreeMap::new();
    let mut image_keys: Vec<String> = CHART_IMAGE_VALUES
        .iter()
        .map(|key| (*key).to_string())
        .collect();
    if let Some(databases) = values
        .get("postgres")
        .and_then(serde_yaml::Value::as_mapping)
    {
        for (id, database) in databases {
            let Some(id) = id.as_str() else {
                continue;
            };
            let enabled =
                database.get("enabled").and_then(serde_yaml::Value::as_bool) == Some(true);
            let supplied = values["infrastructureExistingSecret"]
                .as_str()
                .is_some_and(|name| !name.is_empty())
                || values["infrastructure"].get(id).is_some()
                || values["stackSettings"]["externalBindings"]
                    .get(id)
                    .is_some();
            if enabled && !supplied {
                // Helm cannot see bindings carried only in the manager target.
                if target["config"]["externalBindings"].get(id).is_some()
                    || target["config"]["stackSettings"]["externalBindings"]
                        .get(id)
                        .is_some()
                {
                    return Err(AlienError::new(invalid(&format!(
                        "postgres.{id}.enabled conflicts with the supplied database binding; disable it or include the binding in the same Helm values used online and at the site"
                    ))));
                }
                image_keys.push(format!("postgres.{id}.image"));
            }
        }
    }
    for key in image_keys {
        let image = key
            .split('.')
            .try_fold(&values, |value, part| value.get(part));
        let field = |name: &str| {
            image
                .and_then(|image| image.get(name))
                .and_then(|value| match value {
                    serde_yaml::Value::String(s) => Some(s.clone()),
                    serde_yaml::Value::Number(n) => Some(n.to_string()),
                    _ => None,
                })
                .filter(|value| !value.is_empty())
        };
        match (field("repository"), field("tag")) {
            // A pinned digest wins over the tag in the chart, so it is the image the site needs.
            (Some(repository), _) if field("digest").is_some() => {
                images.insert(
                    key.to_string(),
                    format!("{repository}@{}", field("digest").unwrap_or_default()),
                );
            }
            (Some(repository), Some(tag)) => {
                images.insert(key.to_string(), format!("{repository}:{tag}"));
            }
            (Some(repository), None) => {
                images.insert(key.to_string(), repository);
            }
            _ => {}
        }
    }
    // The chart's templates run these too; a pre-install hook needs the probe
    // image before anything else starts.
    if let Some(template) = sandbox_probe {
        // The template pins it: `"repository" "<repo>" "digest" "sha256:..."`, or, in
        // charts from before the probe was templated, `image: <repo>@sha256:...`.
        let mut words = template.split('"');
        let mut image = None;
        while let Some(word) = words.next() {
            if word == "repository" {
                let repository = words.nth(1);
                let digest = words.find(|w| *w == "digest").and_then(|_| words.nth(1));
                image = repository.zip(digest);
                break;
            }
        }
        let literal = template.lines().find_map(|line| {
            let reference = line.trim().strip_prefix("image:")?.trim().trim_matches('"');
            reference.split_once('@')
        });
        // The install's own `sandbox.cniProbeImage` replaces the pinned default.
        let overridden = values["sandbox"]["cniProbeImage"]
            .as_str()
            .filter(|image| !image.is_empty());
        let reference = match overridden {
            Some(image) => image.to_string(),
            None => {
                let (repository, digest) = image.or(literal).ok_or_else(|| {
                    AlienError::new(invalid("the chart's sandbox probe names no pinned image"))
                })?;
                format!("{repository}@{digest}")
            }
        };
        images.insert(format!("{TEMPLATE_IMAGE_PREFIX}sandboxCniProbe"), reference);
    }
    let metrics_server = &values["clusterBootstrap"]["metricsServer"];
    if metrics_server["enabled"].as_bool() == Some(true) {
        if let Some(image) = metrics_server["image"].as_str().filter(|i| !i.is_empty()) {
            images.insert(
                format!("{TEMPLATE_IMAGE_PREFIX}metricsServer"),
                image.to_string(),
            );
        }
    }
    if !images.contains_key(CHART_IMAGE_VALUES[0]) {
        return Err(AlienError::new(invalid(
            "the chart's values name no Operator image (runtime.image)",
        )));
    }
    Ok(images)
}

/// Whether the chart's values schema takes `airgapped.bundleKeys`, the bundle
/// key chain a site pins. Charts from before the chain refuse it.
pub fn chart_accepts_bundle_keys(chart: &Path) -> Result<bool> {
    let file = std::fs::File::open(chart)
        .into_alien_error()
        .context(file_failed(format!("opening {}", chart.display())))?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    for entry in archive
        .entries()
        .into_alien_error()
        .context(invalid("the chart is not a readable archive"))?
    {
        let mut entry = entry
            .into_alien_error()
            .context(invalid("the chart is not a readable archive"))?;
        let path = entry
            .path()
            .into_alien_error()
            .context(invalid("the chart has an unreadable path"))?
            .into_owned();
        if path.components().count() == 2 && path.ends_with("values.schema.json") {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut entry, &mut text)
                .into_alien_error()
                .context(invalid("the chart's values schema is unreadable"))?;
            let schema: serde_json::Value = serde_json::from_str(&text)
                .into_alien_error()
                .context(invalid("the chart's values schema is not JSON"))?;
            let airgapped = &schema["properties"]["airgapped"];
            return Ok(!airgapped["properties"]["bundleKeys"].is_null()
                || airgapped["additionalProperties"] != serde_json::Value::Bool(false));
        }
    }
    // Without a schema Helm checks nothing.
    Ok(true)
}

/// Whether the chart's sandbox probe takes its image from `sandbox.cniProbeImage`.
/// Charts from before that value exist reject it, so install sets it only when true.
pub fn chart_takes_probe_image(chart: &Path) -> Result<bool> {
    let file = std::fs::File::open(chart)
        .into_alien_error()
        .context(file_failed(format!("opening {}", chart.display())))?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    for entry in archive
        .entries()
        .into_alien_error()
        .context(invalid("the chart is not a readable archive"))?
    {
        let mut entry = entry
            .into_alien_error()
            .context(invalid("the chart is not a readable archive"))?;
        let path = entry
            .path()
            .into_alien_error()
            .context(invalid("the chart has an unreadable path"))?
            .into_owned();
        if path.components().count() == 3 && path.ends_with("templates/sandbox-cni-probe.yaml") {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut entry, &mut text)
                .into_alien_error()
                .context(invalid("the chart's sandbox probe is unreadable"))?;
            return Ok(text.contains("cniProbeImage"));
        }
    }
    Ok(false)
}

fn invalid(message: &str) -> ErrorData {
    ErrorData::BundleInvalid {
        message: message.to_string(),
    }
}

/// Replace every string in `value` that equals a key of `mapping`.
pub fn rewrite_references(value: &mut serde_json::Value, mapping: &HashMap<String, String>) {
    match value {
        serde_json::Value::String(text) => {
            if let Some(replacement) = mapping.get(text.as_str()) {
                *text = replacement.clone();
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                rewrite_references(item, mapping);
            }
        }
        serde_json::Value::Object(map) => {
            for item in map.values_mut() {
                rewrite_references(item, mapping);
            }
        }
        _ => {}
    }
}

/// Every image reference (`"image": "..."`) in a target or stack JSON.
pub fn image_references(value: &serde_json::Value) -> Vec<String> {
    let mut images = Vec::new();
    collect_images(value, &mut images);
    images.sort();
    images.dedup();
    images
}

fn collect_images(value: &serde_json::Value, images: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, item) in map {
                match (key.as_str(), item) {
                    ("image", serde_json::Value::String(image)) if image.contains('/') => {
                        images.push(image.clone())
                    }
                    _ => collect_images(item, images),
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_images(item, images);
            }
        }
        _ => {}
    }
}

/// sha256 of each file under `dir` (except the manifest), keyed by relative path.
pub async fn checksums(dir: &Path) -> Result<BTreeMap<String, String>> {
    let mut sums = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let mut entries = tokio::fs::read_dir(&current)
            .await
            .into_alien_error()
            .context(file_failed("listing bundle files"))?;
        while let Some(entry) = entries
            .next_entry()
            .await
            .into_alien_error()
            .context(file_failed("listing bundle files"))?
        {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let relative = path
                .strip_prefix(dir)
                .expect("walked paths are under the bundle root")
                .to_string_lossy()
                .replace('\\', "/");
            if relative == MANIFEST_FILE || relative == SIGNATURE_FILE {
                continue;
            }
            let bytes = tokio::fs::read(&path)
                .await
                .into_alien_error()
                .context(file_failed(format!("reading {relative}")))?;
            sums.insert(relative, sha256_hex(&bytes));
        }
    }
    Ok(sums)
}

pub use alien_core::bundle_signature::BundleTrust;

/// A bundle that verified, and what the site trusts after it: a site that
/// pinned the Ed25519 key learns the manager's bundle key chain from the
/// first bundle that carries it.
#[derive(Debug, Clone)]
pub struct Verified {
    pub manifest: BundleManifest,
    pub trust: BundleTrust,
}

/// Check a bundle directory: its manifest must be signed as `trust`
/// requires, and every file must match the manifest's checksums.
pub async fn verify(dir: &Path, trust: &BundleTrust) -> Result<Verified> {
    let verified = signed_manifest(dir, trust).await?;
    let manifest = &verified.manifest;
    let actual = checksums(dir).await?;
    if actual != manifest.files {
        let changed: Vec<_> = manifest
            .files
            .iter()
            .filter(|(path, sum)| actual.get(*path) != Some(sum))
            .map(|(path, _)| path.as_str())
            .chain(
                actual
                    .keys()
                    .filter(|path| !manifest.files.contains_key(*path))
                    .map(String::as_str),
            )
            .take(5)
            .collect();
        return Err(AlienError::new(ErrorData::BundleInvalid {
            message: format!("files changed or missing: {}", changed.join(", ")),
        }));
    }
    Ok(verified)
}

/// Verify what an installed copy of a bundle keeps: its signed manifest,
/// target and chart (the images are already in the site's registry). A
/// rollback reinstalls only what this returns.
pub async fn verify_installed(dir: &Path, trust: &BundleTrust) -> Result<Verified> {
    let verified = signed_manifest(dir, trust).await?;
    for path in [TARGET_FILE, verified.manifest.chart.as_str()] {
        let bytes = tokio::fs::read(dir.join(path))
            .await
            .into_alien_error()
            .context(ErrorData::BundleInvalid {
                message: format!("{path} is missing"),
            })?;
        let actual = sha256_hex(&bytes);
        if verified.manifest.files.get(path) != Some(&actual) {
            return Err(AlienError::new(ErrorData::BundleInvalid {
                message: format!("files changed or missing: {path}"),
            }));
        }
    }
    Ok(verified)
}

/// The manifest in `dir`, if it is signed as `trust` requires and its
/// format is one this tool reads.
async fn signed_manifest(dir: &Path, trust: &BundleTrust) -> Result<Verified> {
    let manifest_bytes = tokio::fs::read(dir.join(MANIFEST_FILE))
        .await
        .into_alien_error()
        .context(ErrorData::BundleInvalid {
            message: "no manifest.json".to_string(),
        })?;
    let signature = match tokio::fs::read_to_string(dir.join(SIGNATURE_FILE)).await {
        Ok(signature) => Some(signature),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(file_error(&dir.join(SIGNATURE_FILE), error)),
    };
    let verified =
        alien_core::bundle_signature::verify_manifest(trust, &manifest_bytes, signature.as_deref())
            .map_err(|error| {
                AlienError::new(ErrorData::BundleInvalid {
                    message: {
                        let reason = match error.message.split_once(": ") {
                            Some((_, reason)) => reason.to_string(),
                            None => error.message.clone(),
                        };
                        let reason = match &error.source {
                            Some(source) => format!("{reason} ({})", source.message),
                            None => reason,
                        };
                        format!("the signature does not match what this site trusts: {reason}")
                    },
                })
            })?;
    let manifest: BundleManifest = serde_json::from_slice(&verified.manifest)
        .into_alien_error()
        .context(ErrorData::BundleInvalid {
            message: "manifest.json is not valid".to_string(),
        })?;
    if manifest.format_version != FORMAT_VERSION {
        return Err(AlienError::new(ErrorData::BundleInvalid {
            message: format!(
                "format {} is not supported (this tool reads format {FORMAT_VERSION})",
                manifest.format_version
            ),
        }));
    }
    Ok(Verified {
        manifest,
        trust: verified.trust,
    })
}

/// Pack `dir` into an uncompressed tar at `file`.
pub fn pack(dir: &Path, file: &Path) -> Result<()> {
    let out = std::fs::File::create(file).map_err(|error| file_error(file, error))?;
    let mut builder = tar::Builder::new(out);
    builder
        .append_dir_all(".", dir)
        .map_err(|error| file_error(file, error))?;
    builder.finish().map_err(|error| file_error(file, error))?;
    builder
        .into_inner()
        .map_err(|error| file_error(file, error))?
        .sync_all()
        .map_err(|error| file_error(file, error))
}

/// Unpack a bundle tar into `dir`.
pub fn unpack(file: &Path, dir: &Path) -> Result<()> {
    let input = std::fs::File::open(file)
        .into_alien_error()
        .context(ErrorData::BundleInvalid {
            message: format!("cannot open {}", file.display()),
        })?;
    tar::Archive::new(input)
        .unpack(dir)
        .into_alien_error()
        .context(ErrorData::BundleInvalid {
            message: "not a readable tar archive".to_string(),
        })
}

async fn write_json(path: &Path, value: &serde_json::Value) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value)
        .into_alien_error()
        .context(file_failed("encoding JSON"))?;
    tokio::fs::write(path, bytes)
        .await
        .map_err(|error| file_error(path, error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alien_core::bundle_signature::BundleSigningKey;
    use alien_helm::{
        apply_package_defaults, generate_helm_chart, package_chart, HelmOptions, HelmRegistry,
        LogCollectorDefault, OperatorImageDefault, PackageDefaults,
    };
    use httpmock::prelude::*;

    #[test]
    fn artifact_registry_takes_a_blob_in_one_request() {
        assert!(pushes_monolithically("us-central1-docker.pkg.dev"));
        assert!(pushes_monolithically("europe-docker.pkg.dev"));
        assert!(!pushes_monolithically("123456789012.dkr.ecr.us-east-1.amazonaws.com"));
        assert!(!pushes_monolithically("registry.example.com"));
    }

    #[tokio::test]
    async fn architecture_export_downloads_only_selected_layers_and_preserves_source_mapping() {
        check_architecture_export(false).await;
    }

    #[tokio::test]
    async fn architecture_export_keeps_full_index_for_multiple_matching_variants() {
        check_architecture_export(true).await;
    }

    async fn check_architecture_export(multiple_variants: bool) {
        let registry = MockServer::start_async().await;
        registry
            .mock_async(|when, then| {
                when.method(GET).path("/v2/");
                then.status(200);
            })
            .await;
        let mut descriptors = Vec::new();
        let mut layer_requests = Vec::new();
        let mut manifests = Vec::new();
        let platforms = if multiple_variants {
            [("arm64", "v8"), ("arm64", "v9")]
        } else {
            [("amd64", ""), ("arm64", "")]
        };
        for (architecture, variant) in platforms {
            let config = serde_json::to_vec(
                &serde_json::json!({"os": "linux", "architecture": architecture, "variant": variant}),
            )
            .unwrap();
            let layer = format!("{architecture}/{variant} image contents").into_bytes();
            let config_digest = format!("sha256:{}", sha256_hex(&config));
            let layer_digest = format!("sha256:{}", sha256_hex(&layer));
            registry
                .mock_async(|when, then| {
                    when.method(GET)
                        .path(format!("/v2/test/image/blobs/{config_digest}"));
                    then.status(200).body(&config);
                })
                .await;
            layer_requests.push(
                registry
                    .mock_async(|when, then| {
                        when.method(GET)
                            .path(format!("/v2/test/image/blobs/{layer_digest}"));
                        then.status(200).body(&layer);
                    })
                    .await,
            );
            let manifest = serde_json::to_vec(&serde_json::json!({
                "schemaVersion": 2, "mediaType": OCI_IMAGE_MEDIA_TYPE,
                "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": config_digest, "size": config.len()},
                "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar", "digest": layer_digest, "size": layer.len()}],
            })).unwrap();
            let digest = format!("sha256:{}", sha256_hex(&manifest));
            registry
                .mock_async(|when, then| {
                    when.method(GET)
                        .path(format!("/v2/test/image/manifests/{digest}"));
                    then.status(200)
                        .header("Content-Type", OCI_IMAGE_MEDIA_TYPE)
                        .header("Docker-Content-Digest", &digest)
                        .body(&manifest);
                })
                .await;
            descriptors.push(serde_json::json!({
                "mediaType": OCI_IMAGE_MEDIA_TYPE, "digest": digest, "size": manifest.len(),
                "platform": {"os": "linux", "architecture": architecture, "variant": variant},
            }));
            manifests.push(digest);
        }
        let index = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2, "mediaType": OCI_IMAGE_INDEX_MEDIA_TYPE, "manifests": descriptors,
        }))
        .unwrap();
        let index_digest = format!("sha256:{}", sha256_hex(&index));
        registry
            .mock_async(|when, then| {
                when.method(GET).path("/v2/test/image/manifests/latest");
                then.status(200)
                    .header("Content-Type", OCI_IMAGE_INDEX_MEDIA_TYPE)
                    .header("Docker-Content-Digest", &index_digest)
                    .body(&index);
            })
            .await;
        let source = format!("{}/test/image:latest", registry.address());
        let images = [(
            source.clone(),
            RegistryAccess {
                auth: RegistryAuth::Anonymous,
                insecure: true,
            },
        )];
        let selected = tempfile::tempdir().unwrap();
        let (exported, omitted) = export_images_for_architecture(
            selected.path(),
            &images,
            &BTreeSet::new(),
            Some(platforms[0].0),
        )
        .await
        .unwrap();
        assert_eq!(exported[0].source, source);
        if multiple_variants {
            assert_eq!(exported[0].digest, index_digest);
            assert_eq!(exported[0].media_type, OCI_IMAGE_INDEX_MEDIA_TYPE);
            assert_eq!(
                std::fs::read(blob_path(selected.path(), &index_digest).unwrap()).unwrap(),
                index
            );
        } else {
            assert_eq!(exported[0].digest, manifests[0]);
            assert_eq!(exported[0].media_type, OCI_IMAGE_MEDIA_TYPE);
        }
        assert!(omitted.is_empty());
        layer_requests[0].assert_hits_async(1).await;
        layer_requests[1]
            .assert_hits_async(usize::from(multiple_variants))
            .await;
        let all = tempfile::tempdir().unwrap();
        let (exported, _) = export_images(all.path(), &images, &BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(exported[0].digest, index_digest);
        layer_requests[0].assert_hits_async(2).await;
        layer_requests[1]
            .assert_hits_async(1 + usize::from(multiple_variants))
            .await;
        let absent = tempfile::tempdir().unwrap();
        let error =
            export_images_for_architecture(absent.path(), &images, &BTreeSet::new(), Some("s390x"))
                .await
                .unwrap_err();
        assert!(error.message.contains("no linux/s390x"));
        layer_requests[0].assert_hits_async(2).await;
        layer_requests[1]
            .assert_hits_async(1 + usize::from(multiple_variants))
            .await;
    }

    /// Serves `repository:latest` as one image with its own config and the
    /// given layer, counting layer downloads.
    async fn serve_image<'a>(
        registry: &'a MockServer,
        repository: &str,
        layer: &[u8],
    ) -> (String, String, httpmock::Mock<'a>) {
        let config = serde_json::to_vec(&serde_json::json!({ "repository": repository })).unwrap();
        let config_digest = format!("sha256:{}", sha256_hex(&config));
        let layer_digest = format!("sha256:{}", sha256_hex(layer));
        registry
            .mock_async(|when, then| {
                when.method(GET)
                    .path(format!("/v2/{repository}/blobs/{config_digest}"));
                then.status(200).body(&config);
            })
            .await;
        let layer_requests = registry
            .mock_async(|when, then| {
                when.method(GET)
                    .path(format!("/v2/{repository}/blobs/{layer_digest}"));
                then.status(200).body(layer);
            })
            .await;
        let manifest = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2, "mediaType": OCI_IMAGE_MEDIA_TYPE,
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": config_digest, "size": config.len()},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar", "digest": layer_digest, "size": layer.len()}],
        }))
        .unwrap();
        let digest = format!("sha256:{}", sha256_hex(&manifest));
        registry
            .mock_async(|when, then| {
                when.method(GET)
                    .path(format!("/v2/{repository}/manifests/latest"));
                then.status(200)
                    .header("Content-Type", OCI_IMAGE_MEDIA_TYPE)
                    .header("Docker-Content-Digest", &digest)
                    .body(&manifest);
            })
            .await;
        (
            format!("{}/{repository}:latest", registry.address()),
            layer_digest,
            layer_requests,
        )
    }

    /// A site registry keeps layers per repository. A layer the site holds
    /// under one image must still travel for another image that needs it.
    #[tokio::test]
    async fn left_out_layers_are_matched_per_repository() {
        let registry = MockServer::start_async().await;
        registry
            .mock_async(|when, then| {
                when.method(GET).path("/v2/");
                then.status(200);
            })
            .await;
        let shared = b"base layer both images use";
        let (operator, layer, operator_layer) =
            serve_image(&registry, "vendor/operator", shared).await;
        let (setup, _, setup_layer) = serve_image(&registry, "vendor/app", shared).await;
        let access = || RegistryAccess {
            auth: RegistryAuth::Anonymous,
            insecure: true,
        };

        // The site installed the Operator image only.
        let installed = tempfile::tempdir().unwrap();
        let (installed_images, _) = export_images(
            installed.path(),
            &[(operator.clone(), access())],
            &BTreeSet::new(),
        )
        .await
        .unwrap();
        let site_has = blob_inventory(installed.path(), &installed_images)
            .await
            .unwrap();
        assert!(site_has.contains(&inventory_key("vendor/operator", &layer)));
        assert!(!site_has.contains(&inventory_key("vendor/app", &layer)));
        assert!(
            !site_has.contains(&layer),
            "inventory keys name the repository"
        );
        operator_layer.assert_hits_async(1).await;

        // The next update adds an image in another repository with the same layer.
        let update = tempfile::tempdir().unwrap();
        let (images, omitted) = export_images(
            update.path(),
            &[(operator.clone(), access()), (setup, access())],
            &site_has,
        )
        .await
        .unwrap();
        assert!(
            blob_path(update.path(), &layer).unwrap().exists(),
            "the layer travels for vendor/app"
        );
        setup_layer.assert_hits_async(1).await;
        operator_layer.assert_hits_async(1).await;
        assert!(omitted.contains(&layer), "left out for vendor/operator");
        let after = blob_inventory(update.path(), &images).await.unwrap();
        assert!(after.contains(&inventory_key("vendor/operator", &layer)));
        assert!(after.contains(&inventory_key("vendor/app", &layer)));

        // A report from an older site lists bare digests: nothing is left out.
        let legacy: BTreeSet<String> = [layer.clone()].into();
        let full = tempfile::tempdir().unwrap();
        let (_, omitted) = export_images(full.path(), &[(operator, access())], &legacy)
            .await
            .unwrap();
        assert!(omitted.is_empty());
        operator_layer.assert_hits_async(2).await;
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn packing_reports_a_full_destination() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("payload"), b"bundle contents").unwrap();
        let error = pack(dir.path(), Path::new("/dev/full")).unwrap_err();
        assert_eq!(error.code, "DISK_FULL");
        assert!(error.message.contains("/dev/full"));
        assert!(error.message.contains("bytes"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn downloaded_blob_reports_pending_write_errors() {
        let registry = MockServer::start_async().await;
        let digest = format!("sha256:{}", sha256_hex(b"x"));
        let download = registry
            .mock_async(|when, then| {
                when.method(GET)
                    .path(format!("/v2/test/image/blobs/{digest}"));
                then.status(200).body("x");
            })
            .await;
        let access = RegistryAccess {
            auth: RegistryAuth::Anonymous,
            insecure: true,
        };
        let client = client(&access);
        let reference = format!("{}/test/image:latest", registry.address())
            .parse()
            .unwrap();
        // A single buffered write can finish before the filesystem reports the error.
        let error = pull_blob_to_file(&client, &reference, &digest, Path::new("/dev/full"))
            .await
            .expect_err("a failed file write must fail the download");
        assert_eq!(error.code, "DISK_FULL");
        assert!(error.message.contains("/dev/full"));
        assert!(error.message.contains("bytes"));
        assert!(
            error.to_string().contains("No space left on device"),
            "{error}"
        );
        download.assert_async().await;
    }

    #[tokio::test]
    async fn downloaded_blob_is_complete_before_returning() {
        let registry = MockServer::start_async().await;
        let bytes: Vec<u8> = (0..8 * 1024 * 1024 + 123)
            .map(|i| (i % 251) as u8)
            .collect();
        let digest = format!("sha256:{}", sha256_hex(&bytes));
        let download = registry
            .mock_async(|when, then| {
                when.method(GET)
                    .path(format!("/v2/test/image/blobs/{digest}"));
                then.status(200).body(bytes.clone());
            })
            .await;
        let access = RegistryAccess {
            auth: RegistryAuth::Anonymous,
            insecure: true,
        };
        let client = client(&access);
        let reference = format!("{}/test/image:latest", registry.address())
            .parse()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blob");
        pull_blob_to_file(&client, &reference, &digest, &path)
            .await
            .unwrap();
        // Read synchronously so a later filesystem task cannot finish a pending write for us.
        let downloaded = std::fs::read(&path).unwrap();
        assert_eq!(downloaded.len(), bytes.len());
        assert_eq!(format!("sha256:{}", sha256_hex(&downloaded)), digest);
        download.assert_async().await;
    }

    #[tokio::test]
    async fn imports_nested_manifests_when_registry_omits_location() {
        let registry = MockServer::start_async().await;
        let _ping = registry
            .mock_async(|when, then| {
                when.method(GET).path("/v2/");
                then.status(200);
            })
            .await;
        let child = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2, "mediaType": OCI_IMAGE_INDEX_MEDIA_TYPE, "manifests": []
        }))
        .unwrap();
        let child_digest = format!("sha256:{}", sha256_hex(&child));
        let parent = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2, "mediaType": OCI_IMAGE_INDEX_MEDIA_TYPE,
            "manifests": [{"mediaType": OCI_IMAGE_INDEX_MEDIA_TYPE,
                "digest": child_digest, "size": child.len()}]
        }))
        .unwrap();
        let parent_digest = format!("sha256:{}", sha256_hex(&parent));
        let missing = registry
            .mock_async(|when, then| {
                when.path(format!("/v2/site/image/manifests/{parent_digest}"));
                then.status(404).json_body(serde_json::json!({
                    "errors": [{"code": "MANIFEST_UNKNOWN", "message": "not found"}]
                }));
            })
            .await;
        let child_push = registry
            .mock_async(|when, then| {
                when.method(PUT)
                    .path_matches(
                        httpmock::Regex::new(&format!(
                            "^/v2/site/image/manifests/sha256[:-]{}$",
                            &child_digest[7..]
                        ))
                        .unwrap(),
                    )
                    .body(String::from_utf8(child.clone()).unwrap());
                then.status(201);
            })
            .await;
        let parent_push = registry
            .mock_async(|when, then| {
                when.method(PUT)
                    .path("/v2/site/image/manifests/v1")
                    .body(String::from_utf8(parent.clone()).unwrap());
                then.status(201);
            })
            .await;
        let layout = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(layout.path().join("blobs/sha256")).unwrap();
        std::fs::write(blob_path(layout.path(), &child_digest).unwrap(), child).unwrap();
        std::fs::write(blob_path(layout.path(), &parent_digest).unwrap(), parent).unwrap();
        let source = "source.example.com/image:v1";
        let images = [BundleImage {
            source: source.into(),
            repository: "image".into(),
            tag: Some("v1".into()),
            digest: parent_digest.clone(),
            media_type: OCI_IMAGE_INDEX_MEDIA_TYPE.into(),
        }];
        let prefix = format!("{}/site", registry.address());
        let mapping = import_images(
            layout.path(),
            &images,
            &prefix,
            &RegistryAccess {
                auth: RegistryAuth::Anonymous,
                insecure: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(mapping[source], format!("{prefix}/image@{parent_digest}"));
        assert!(missing.hits_async().await >= 1);
        child_push.assert_async().await;
        parent_push.assert_async().await;
    }

    #[tokio::test]
    async fn existing_digest_skips_writes_and_missing_repository_can_be_pushed() {
        let registry = MockServer::start_async().await;
        let _ping = registry
            .mock_async(|when, then| {
                when.method(GET).path("/v2/");
                then.status(200);
            })
            .await;
        let manifest = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2, "mediaType": OCI_IMAGE_INDEX_MEDIA_TYPE, "manifests": []
        }))
        .unwrap();
        let digest = format!("sha256:{}", sha256_hex(&manifest));
        let path = format!("/v2/site/image/manifests/{digest}");
        let mut existing = registry
            .mock_async(|when, then| {
                when.method(httpmock::Method::HEAD).path(&path);
                then.status(200).header("Docker-Content-Digest", &digest);
            })
            .await;
        let mut writes = registry
            .mock_async(|when, then| {
                when.method(PUT);
                then.status(201);
            })
            .await;
        let layout = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(layout.path().join("blobs/sha256")).unwrap();
        std::fs::write(blob_path(layout.path(), &digest).unwrap(), manifest).unwrap();
        let images = [BundleImage {
            source: "source.example.com/image:v1".into(),
            repository: "image".into(),
            tag: Some("v1".into()),
            digest: digest.clone(),
            media_type: OCI_IMAGE_INDEX_MEDIA_TYPE.into(),
        }];
        let prefix = format!("{}/site", registry.address());
        let access = RegistryAccess {
            auth: RegistryAuth::Anonymous,
            insecure: true,
        };
        let mapping = import_images(layout.path(), &images, &prefix, &access)
            .await
            .unwrap();
        assert_eq!(
            mapping[&images[0].source],
            format!("{prefix}/image@{digest}")
        );
        existing.assert_async().await;
        writes.assert_hits_async(0).await;
        existing.delete_async().await;
        for (index, status) in [401, 403].into_iter().enumerate() {
            let mut missing = registry
                .mock_async(|when, then| {
                    when.path(&path);
                    then.status(status);
                })
                .await;
            // Registries may hide nonexistent repositories from read requests but
            // accept the authorized first push that creates the repository.
            import_images(layout.path(), &images, &prefix, &access)
                .await
                .unwrap();
            writes.assert_hits_async(index + 1).await;
            missing.delete_async().await;
        }
        let mut unavailable = registry
            .mock_async(|when, then| {
                when.path(&path);
                then.status(500);
            })
            .await;
        assert!(import_images(layout.path(), &images, &prefix, &access)
            .await
            .is_err());
        writes.assert_hits_async(2).await;
        unavailable.delete_async().await;
        writes.delete_async().await;
        let _missing = registry
            .mock_async(|when, then| {
                when.method(httpmock::Method::HEAD).path(&path);
                then.status(403);
            })
            .await;
        let denied_write = registry
            .mock_async(|when, then| {
                when.method(PUT);
                then.status(403);
            })
            .await;
        assert!(import_images(layout.path(), &images, &prefix, &access)
            .await
            .is_err());
        denied_write.assert_hits_async(1).await;
    }

    #[test]
    fn finds_and_rewrites_image_references() {
        let mut target = serde_json::json!({
            "releaseInfo": {"stack": {"resources": {
                "api": {"config": {"code": {"type": "image", "image": "manager.example.com:5050/artifacts/default:api-1"}}},
                "worker": {"config": {"code": {"type": "image", "image": "manager.example.com:5050/artifacts/default:w-1"}}},
                "db": {"config": {"image": "not-a-registry-image"}}
            }}}
        });
        let images = image_references(&target);
        assert_eq!(
            images,
            vec![
                "manager.example.com:5050/artifacts/default:api-1".to_string(),
                "manager.example.com:5050/artifacts/default:w-1".to_string(),
            ]
        );

        let mapping = HashMap::from([(
            images[0].clone(),
            "registry.internal/acme/artifacts/default@sha256:abc".to_string(),
        )]);
        rewrite_references(&mut target, &mapping);
        assert_eq!(
            target["releaseInfo"]["stack"]["resources"]["api"]["config"]["code"]["image"],
            "registry.internal/acme/artifacts/default@sha256:abc"
        );
        assert_eq!(
            target["releaseInfo"]["stack"]["resources"]["worker"]["config"]["code"]["image"],
            "manager.example.com:5050/artifacts/default:w-1"
        );
    }

    #[test]
    fn chart_images_include_the_images_only_templates_name() {
        let stack = alien_core::Stack::new("app".to_string())
            .add(
                alien_core::Sandbox::new("agent".to_string())
                    .code(alien_core::SandboxCode::Image {
                        image: "ubuntu:24.04".to_string(),
                        bundled_from: None,
                    })
                    .egress(alien_core::SandboxEgress::Internet)
                    .lifecycle(alien_core::SandboxLifecyclePolicy {
                        max_lifetime_seconds: Some(3600),
                        idle_pause_seconds: None,
                        ..Default::default()
                    })
                    .build(),
                alien_core::ResourceLifecycle::Frozen,
            )
            .build();
        let chart = generate_helm_chart(
            &stack,
            HelmOptions {
                registry: &HelmRegistry::built_in(),
                stack_settings: Default::default(),
                chart_name: "app".to_string(),
            },
        )
        .unwrap();
        let chart = apply_package_defaults(
            chart,
            &PackageDefaults {
                version: Some("1.0.0"),
                management_url: Some("https://manager.example.com"),
                operator_image: Some(OperatorImageDefault {
                    repository: "registry.example.com/alien-operator",
                    tag: "1.2.3",
                }),
                log_collector: Some(LogCollectorDefault::PodApi),
                registry_pull_secret: false,
                setup: None,
            },
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app-1.0.0.tgz");
        std::fs::write(&path, package_chart(&chart).unwrap()).unwrap();

        let images = chart_images(&path, &serde_json::Value::Null, &[]).unwrap();
        assert_eq!(
            images["template.sandboxCniProbe"],
            "docker.io/library/python@sha256:70729b46c69b4f1e97c4822c1af3df53a1476cf5ddc6c087c0c10bc3a5678c2f",
            "the pre-install probe runs from the mirror, so the bundle must carry it"
        );
        assert!(!images.contains_key("template.metricsServer"));

        // The site's own probe image replaces the default in the bundle.
        let custom: serde_yaml::Value = serde_yaml::from_str(
            "sandbox: {cniProbeImage: 'registry.site.internal/probe:1@sha256:bbbb'}",
        )
        .unwrap();
        let images = chart_images(&path, &serde_json::Value::Null, &[custom]).unwrap();
        assert_eq!(
            images["template.sandboxCniProbe"],
            "registry.site.internal/probe:1@sha256:bbbb"
        );

        let metrics: serde_yaml::Value =
            serde_yaml::from_str("clusterBootstrap: {metricsServer: {enabled: true}}").unwrap();
        let images = chart_images(&path, &serde_json::Value::Null, &[metrics]).unwrap();
        assert_eq!(
            images["template.metricsServer"],
            "registry.k8s.io/metrics-server/metrics-server:v0.8.1"
        );
        assert!(chart_takes_probe_image(&path).unwrap());
    }

    /// A chart packaged by the previous Manager writes the probe image literally and
    /// has no `sandbox.cniProbeImage` value; a new CLI must still bundle from it.
    #[test]
    fn chart_images_read_the_previous_literal_probe_image() {
        let digest = "sha256:70729b46c69b4f1e97c4822c1af3df53a1476cf5ddc6c087c0c10bc3a5678c2f";
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            for (name, text) in [
                (
                    "app/values.yaml",
                    "runtime:\n  image:\n    repository: registry.example.com/alien-operator\n    tag: 1.2.3\n".to_string(),
                ),
                (
                    "app/templates/sandbox-cni-probe.yaml",
                    format!("      containers:\n        - name: probe\n          image: docker.io/library/python@{digest}\n"),
                ),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_size(text.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, name, text.as_bytes()).unwrap();
            }
            builder.finish().unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app-1.0.0.tgz");
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut encoder, &tar_bytes).unwrap();
        std::fs::write(&path, encoder.finish().unwrap()).unwrap();

        let images = chart_images(&path, &serde_json::Value::Null, &[]).unwrap();
        assert_eq!(
            images["template.sandboxCniProbe"],
            format!("docker.io/library/python@{digest}")
        );
        assert!(!chart_takes_probe_image(&path).unwrap());
    }

    #[test]
    fn chart_images_are_the_images_a_packaged_chart_runs() {
        // A chart packaged the way a manager serves it, with a digest-pinned
        // Operator the way published charts pin it.
        let stack = alien_core::Stack::new("app".to_string())
            .add(
                alien_core::Postgres::new("database".into())
                    .version("16".into())
                    .build(),
                alien_core::ResourceLifecycle::Frozen,
            )
            .add(
                alien_core::Postgres::new("analytics".into())
                    .version("17".into())
                    .build(),
                alien_core::ResourceLifecycle::Frozen,
            )
            .build();
        let chart = generate_helm_chart(
            &stack,
            HelmOptions {
                registry: &HelmRegistry::built_in(),
                stack_settings: Default::default(),
                chart_name: "app".to_string(),
            },
        )
        .unwrap();
        let tag = format!("1.2.3@sha256:{}", "a".repeat(64));
        let chart = apply_package_defaults(
            chart,
            &PackageDefaults {
                version: Some("1.0.0"),
                management_url: Some("https://manager.example.com"),
                operator_image: Some(OperatorImageDefault {
                    repository: "registry.example.com/alien-operator",
                    tag: &tag,
                }),
                log_collector: Some(LogCollectorDefault::PodApi),
                registry_pull_secret: false,
                setup: None,
            },
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app-1.0.0.tgz");
        std::fs::write(&path, package_chart(&chart).unwrap()).unwrap();

        let enabled: serde_yaml::Value = serde_yaml::from_str(
            "postgres:\n  database:\n    enabled: true\n  analytics:\n    enabled: true\n",
        )
        .unwrap();
        let images = chart_images(&path, &serde_json::Value::Null, &[enabled.clone()]).unwrap();
        let digest = format!("sha256:{}", "b".repeat(64));
        let pinned: serde_yaml::Value = serde_yaml::from_str(&format!(
            "runtime: {{image: {{digest: '{digest}'}}, cleanup: {{onUninstall: {{image: {{digest: '{digest}'}}}}}}}}"
        ))
        .unwrap();
        let pinned = chart_images(&path, &serde_json::Value::Null, &[pinned]).unwrap();
        assert_eq!(
            pinned["runtime.image"],
            format!("registry.example.com/alien-operator@{digest}")
        );
        assert!(pinned["runtime.cleanup.onUninstall.image"].ends_with(&format!("@{digest}")));
        let disabled = chart_images(&path, &serde_json::Value::Null, &[]).unwrap();
        assert!(!disabled.keys().any(|key| key.starts_with("postgres.")));
        for target in [
            serde_json::json!({"config":{"externalBindings":{"database":{"type":"postgres","service":"external"}}}}),
            serde_json::json!({"config":{"stackSettings":{"externalBindings":{"database":{"type":"postgres","service":"external"}}}}}),
        ] {
            let error = chart_images(&path, &target, &[enabled.clone()]).unwrap_err();
            assert!(error.message.contains("postgres.database.enabled"));
            let supplied: serde_yaml::Value = serde_yaml::from_str(
                "stackSettings: {externalBindings: {database: {type: postgres, service: external}}}",
            ).unwrap();
            let images = chart_images(&path, &target, &[enabled.clone(), supplied]).unwrap();
            assert!(!images.contains_key("postgres.database.image"));
            assert!(images.contains_key("postgres.analytics.image"));
        }
        for supplied in [
            "infrastructure: {database: {type: postgres, service: external}}",
            "stackSettings: {externalBindings: {database: {type: postgres, service: external}}}",
            "infrastructureExistingSecret: supplied-bindings",
        ] {
            let overrides = [enabled.clone(), serde_yaml::from_str(supplied).unwrap()];
            let supplied = chart_images(&path, &serde_json::Value::Null, &overrides).unwrap();
            assert!(!supplied.contains_key("postgres.database.image"));
        }
        assert_eq!(
            images,
            BTreeMap::from([
                (
                    "postgres.database.image".into(),
                    "pgvector/pgvector:pg16-bookworm".into()
                ),
                (
                    "postgres.analytics.image".into(),
                    "pgvector/pgvector:pg17-bookworm".into()
                ),
                (
                    "runtime.image".to_string(),
                    format!("registry.example.com/alien-operator:{tag}")
                ),
                (
                    "runtime.cleanup.onUninstall.image".to_string(),
                    "alpine/k8s:1.32.0".to_string()
                ),
            ])
        );
        // Each one is a reference the bundler can pull.
        for image in images.values() {
            image.parse::<Reference>().expect(image);
        }
    }

    #[tokio::test]
    async fn verify_rejects_changed_files() {
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::write(dir.path().join(TARGET_FILE), b"{}")
            .await
            .unwrap();
        let manifest = BundleManifest {
            format_version: FORMAT_VERSION,
            deployment_id: "dep_1".to_string(),
            deployment_name: "customer-1".to_string(),
            release_id: "rel_1".to_string(),
            sequence: 1,
            created_at: "now".to_string(),
            stack_id: "app".to_string(),
            images: vec![],
            chart_images: BTreeMap::new(),
            chart: "chart/app.tgz".to_string(),
            files: checksums(dir.path()).await.unwrap(),
            omitted_blobs: BTreeSet::new(),
            telemetry_ack: None,
            deletion_policy: None,
        };
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        tokio::fs::write(dir.path().join(MANIFEST_FILE), &manifest_bytes)
            .await
            .unwrap();
        let key = BundleSigningKey::from_seed([5; 32]);
        let trusted = key.public_key();

        let error = verify(dir.path(), &BundleTrust::Legacy(trusted.clone()))
            .await
            .expect_err("an unsigned bundle fails");
        assert!(error.message.contains("not signed"), "{}", error.message);

        tokio::fs::write(dir.path().join(SIGNATURE_FILE), key.sign(&manifest_bytes))
            .await
            .unwrap();
        verify(dir.path(), &BundleTrust::Legacy(trusted.clone()))
            .await
            .expect("untouched bundle verifies");

        let other = BundleSigningKey::from_seed([6; 32]).public_key();
        let error = verify(dir.path(), &BundleTrust::Legacy(other.clone()))
            .await
            .expect_err("a bundle signed by another key fails");
        assert_eq!(error.code, "AIRGAP_BUNDLE_INVALID");

        tokio::fs::write(dir.path().join(TARGET_FILE), b"{\"tampered\":true}")
            .await
            .unwrap();
        let error = verify(dir.path(), &BundleTrust::Legacy(trusted.clone()))
            .await
            .expect_err("tampered bundle fails");
        assert_eq!(error.code, "AIRGAP_BUNDLE_INVALID");
        assert!(error.message.contains(TARGET_FILE));
    }

    #[tokio::test]
    async fn a_bundle_with_the_key_chain_moves_the_site_to_it() {
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::write(dir.path().join(TARGET_FILE), b"{}")
            .await
            .unwrap();
        let manifest = BundleManifest {
            format_version: FORMAT_VERSION,
            deployment_id: "dep_1".to_string(),
            deployment_name: "customer-1".to_string(),
            release_id: "rel_1".to_string(),
            sequence: 1,
            created_at: "now".to_string(),
            stack_id: "app".to_string(),
            images: vec![],
            chart_images: BTreeMap::new(),
            chart: "chart/app.tgz".to_string(),
            files: checksums(dir.path()).await.unwrap(),
            omitted_blobs: BTreeSet::new(),
            telemetry_ack: None,
            deletion_policy: None,
        };
        let signer = alien_core::bundle_signature::BundleSigner::with_composite(
            BundleSigningKey::from_seed([5; 32]),
            alien_signing::SecretKey::hybrid_from_secret_bytes(&[6; 32], &[6; 32]).unwrap(),
        )
        .unwrap();
        let signed = signer
            .sign(&serde_json::to_vec(&manifest).unwrap(), true)
            .unwrap();
        tokio::fs::write(dir.path().join(MANIFEST_FILE), &signed.manifest)
            .await
            .unwrap();
        let pin = BundleTrust::Legacy(signer.public_key());

        // No manifest.sig: the chain signature is enough.
        let verified = verify(dir.path(), &pin).await.unwrap();
        assert_eq!(verified.manifest.release_id, "rel_1");
        assert!(matches!(verified.trust, BundleTrust::Chain(_)));
        let chain = verified.trust;
        verify(dir.path(), &chain).await.unwrap();

        // The signed file list still decides: a file it doesn't name fails.
        tokio::fs::write(dir.path().join("extra"), b"x")
            .await
            .unwrap();
        let error = verify(dir.path(), &chain).await.unwrap_err();
        assert!(error.message.contains("extra"), "{}", error.message);
    }

    #[tokio::test]
    async fn an_installed_copy_is_verified_without_its_images() {
        // What `alien-deploy` keeps for a rollback: the signed manifest, the
        // target and the chart, but not the image layers.
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::create_dir_all(dir.path().join(CHART_DIR))
            .await
            .unwrap();
        tokio::fs::write(dir.path().join(TARGET_FILE), b"{}")
            .await
            .unwrap();
        tokio::fs::write(dir.path().join("chart/app-1.0.0.tgz"), b"chart")
            .await
            .unwrap();
        tokio::fs::create_dir_all(dir.path().join(OCI_DIR))
            .await
            .unwrap();
        tokio::fs::write(dir.path().join("oci/index.json"), b"{}")
            .await
            .unwrap();
        let manifest = BundleManifest {
            format_version: FORMAT_VERSION,
            deployment_id: "dep_1".to_string(),
            deployment_name: "customer-1".to_string(),
            release_id: "rel_1".to_string(),
            sequence: 1,
            created_at: "now".to_string(),
            stack_id: "app".to_string(),
            images: vec![],
            chart_images: BTreeMap::new(),
            chart: "chart/app-1.0.0.tgz".to_string(),
            files: checksums(dir.path()).await.unwrap(),
            omitted_blobs: BTreeSet::new(),
            telemetry_ack: None,
            deletion_policy: None,
        };
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        let key = BundleSigningKey::from_seed([5; 32]);
        tokio::fs::write(dir.path().join(MANIFEST_FILE), &manifest_bytes)
            .await
            .unwrap();
        tokio::fs::write(dir.path().join(SIGNATURE_FILE), key.sign(&manifest_bytes))
            .await
            .unwrap();
        tokio::fs::remove_dir_all(dir.path().join(OCI_DIR))
            .await
            .unwrap();

        verify_installed(dir.path(), &BundleTrust::Legacy(key.public_key()))
            .await
            .expect("the kept files verify without the image layers");

        let other = BundleSigningKey::from_seed([6; 32]).public_key();
        verify_installed(dir.path(), &BundleTrust::Legacy(other.clone()))
            .await
            .expect_err("another key is refused");

        for (path, tampered) in [
            (TARGET_FILE, &b"{\"injected\":true}"[..]),
            ("chart/app-1.0.0.tgz", b"other chart"),
        ] {
            let original = tokio::fs::read(dir.path().join(path)).await.unwrap();
            tokio::fs::write(dir.path().join(path), tampered)
                .await
                .unwrap();
            let error = verify_installed(dir.path(), &BundleTrust::Legacy(key.public_key()))
                .await
                .expect_err("a changed file is refused");
            assert!(error.message.contains(path), "{}", error.message);
            tokio::fs::write(dir.path().join(path), original)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn verify_rejects_a_manifest_rewritten_to_match_changed_files() {
        // Someone who changes a file and recomputes the checksums in
        // manifest.json still can't produce a valid signature.
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::write(dir.path().join(TARGET_FILE), b"{}")
            .await
            .unwrap();
        let mut manifest = BundleManifest {
            format_version: FORMAT_VERSION,
            deployment_id: "dep_1".to_string(),
            deployment_name: "customer-1".to_string(),
            release_id: "rel_1".to_string(),
            sequence: 1,
            created_at: "now".to_string(),
            stack_id: "app".to_string(),
            images: vec![],
            chart_images: BTreeMap::new(),
            chart: "chart/app.tgz".to_string(),
            files: checksums(dir.path()).await.unwrap(),
            omitted_blobs: BTreeSet::new(),
            telemetry_ack: None,
            deletion_policy: None,
        };
        let key = BundleSigningKey::from_seed([5; 32]);
        let signature = key.sign(&serde_json::to_vec(&manifest).unwrap());

        tokio::fs::write(dir.path().join(TARGET_FILE), b"{\"tampered\":true}")
            .await
            .unwrap();
        manifest.files = checksums(dir.path()).await.unwrap();
        tokio::fs::write(
            dir.path().join(MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .await
        .unwrap();
        tokio::fs::write(dir.path().join(SIGNATURE_FILE), signature)
            .await
            .unwrap();

        let error = verify(dir.path(), &BundleTrust::Legacy(key.public_key()))
            .await
            .expect_err("a rewritten manifest fails");
        assert!(error.message.contains("signature"), "{}", error.message);
    }
}
