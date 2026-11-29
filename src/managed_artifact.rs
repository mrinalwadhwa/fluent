//! Validate and read files from the host-managed Work artifact tree.
use crate::work_model::BoundRecheckArtifact;
use anyhow::{Result, bail};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, BufRead, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

pub(crate) fn validate_managed_file_path(project_root: &Path, relative: &str) -> Result<PathBuf> {
    let relative_path = Path::new(relative);
    let managed_root = Path::new(".fluent/work/artifacts");
    if relative_path.components().collect::<PathBuf>().as_os_str() != relative_path.as_os_str()
        || relative_path.as_os_str().is_empty()
        || relative_path.is_absolute()
        || !relative_path.starts_with(managed_root)
    {
        bail!("artifact path must stay under the managed artifact root");
    }
    let components = relative_path.components().collect::<Vec<_>>();
    if components.len() <= managed_root.components().count()
        || components
            .iter()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        bail!("artifact path must use normal managed components");
    }
    let full_path = project_root.join(relative_path);
    let mut current = project_root.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        let Component::Normal(part) = component else {
            unreachable!("validated artifact component");
        };
        current.push(part);
        let metadata = fs::symlink_metadata(&current)?;
        if metadata.file_type().is_symlink() {
            bail!("artifact path must not traverse a symlink");
        }
        let is_last = index + 1 == components.len();
        if (is_last && !metadata.is_file()) || (!is_last && !metadata.is_dir()) {
            bail!("artifact path has an invalid file type");
        }
    }
    Ok(full_path)
}

pub(crate) fn bound_recovery_artifact(
    project_root: &Path,
    path: &str,
) -> Result<(BoundRecheckArtifact, Vec<u8>)> {
    let file = open_managed_artifact(project_root, path)?;
    let limit = 16 * 1024 * 1024;
    let metadata = file.metadata()?;
    anyhow::ensure!(
        metadata.len() <= limit,
        "verification artifact is not a regular bounded file: {path}"
    );
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(limit + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= limit,
        "verification artifact exceeds the bounded read limit: {path}"
    );
    Ok(bind_bytes(path, bytes))
}

/// Bind the full Tester result used at recheck launch or proof assessment.
/// The producer can write results larger than the metadata read limit.
pub(crate) fn read_bound_tester_results(
    project_root: &Path,
    path: &str,
) -> Result<(BoundRecheckArtifact, Vec<u8>)> {
    let mut bytes = Vec::new();
    open_managed_artifact(project_root, path)?.read_to_end(&mut bytes)?;
    Ok(bind_bytes(path, bytes))
}

fn bind_bytes(path: &str, bytes: Vec<u8>) -> (BoundRecheckArtifact, Vec<u8>) {
    (
        BoundRecheckArtifact {
            path: path.to_string(),
            digest: format!("sha256:{:x}", Sha256::digest(&bytes)),
        },
        bytes,
    )
}

fn open_managed_artifact(project_root: &Path, path: &str) -> Result<fs::File> {
    let resolved = validate_managed_file_path(project_root, path)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(resolved)?;
    anyhow::ensure!(
        file.metadata()?.is_file(),
        "artifact is not a regular file: {path}"
    );
    Ok(file)
}

pub(crate) fn is_recheck_command_log(name: &str) -> bool {
    name.strip_prefix("commands/")
        .and_then(|name| name.split_once('-'))
        .is_some_and(|(position, suffix)| {
            !position.is_empty()
                && position.bytes().all(|byte| byte.is_ascii_digit())
                && matches!(suffix, "stdout.log" | "stderr.log")
        })
}

/// Hash the same bytes sent to the destination without imposing the structured
/// artifact size limit on command output.
pub(crate) fn stream_command_log(
    project_root: &Path,
    path: &str,
    mut destination: impl Write,
) -> Result<String> {
    let mut file = io::BufReader::new(open_managed_artifact(project_root, path)?);
    let mut digest = Sha256::new();
    loop {
        let bytes = file.fill_buf()?;
        if bytes.is_empty() {
            break;
        }
        destination.write_all(bytes)?;
        digest.update(bytes);
        let length = bytes.len();
        file.consume(length);
    }
    Ok(format!("sha256:{:x}", digest.finalize()))
}
