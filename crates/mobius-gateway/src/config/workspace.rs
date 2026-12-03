use super::{
    Component, Error, MAX_WORKSPACE_DIRECTORY_NAME_BYTES, Path, PathBuf, Result, TlsConfig, env, fs,
};
use sha2::Digest as _;

/// A canonical workspace directory checked against the gateway's private boundaries.
#[derive(Debug)]
pub(crate) struct CanonicalWorkspace(PathBuf);

impl CanonicalWorkspace {
    pub(crate) fn into_path(self) -> PathBuf {
        self.0
    }

    /// Canonicalizes a test fixture directory without the gateway boundary check.
    #[cfg(test)]
    pub(crate) fn for_test(path: &Path) -> Self {
        Self(fs::canonicalize(path).expect("test workspace"))
    }
}

impl std::ops::Deref for CanonicalWorkspace {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

pub(crate) fn validate_chat_workspace(
    path: &Path,
    state_dir: &Path,
    tls: Option<&TlsConfig>,
) -> Result<CanonicalWorkspace> {
    let path = fs::canonicalize(path)?;
    if !path.is_dir() || path.parent().is_none() {
        return Err(Error::Invalid(
            "workspace must be an existing non-root directory".into(),
        ));
    }
    validate_workspace_boundaries(&path, state_dir, tls)?;
    Ok(CanonicalWorkspace(path))
}

pub(crate) fn create_workspace_directory(
    parent: &Path,
    name: &str,
    state_dir: &Path,
    tls: Option<&TlsConfig>,
) -> Result<PathBuf> {
    let parent = fs::canonicalize(parent)?;
    if !parent.is_dir() {
        return Err(Error::Invalid(
            "workspace parent must be a directory".into(),
        ));
    }

    let name = name.trim();
    if name.is_empty()
        || name.len() > MAX_WORKSPACE_DIRECTORY_NAME_BYTES
        || name.as_bytes().contains(&0)
        || name.bytes().any(|byte| byte == b'/' || byte == b'\\')
    {
        return Err(Error::Invalid(format!(
            "workspace directory name must be 1–{MAX_WORKSPACE_DIRECTORY_NAME_BYTES} bytes and contain no path separators"
        )));
    }
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        return Err(Error::Invalid(
            "workspace directory name must be one path component".into(),
        ));
    }

    let path = parent.join(name);
    validate_workspace_boundaries(&path, state_dir, tls)?;
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            return Err(Error::Invalid("workspace directory already exists".into()));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    fs::create_dir(&path)?;
    let created = validate_chat_workspace(&path, state_dir, tls).and_then(|path| {
        initialize_workspace_repository(&path)?;
        Ok(path.into_path())
    });
    match created {
        Ok(path) => Ok(path),
        Err(error) => {
            if let Err(cleanup) = fs::remove_dir_all(&path) {
                tracing::warn!(path = %path.display(), %cleanup, "failed to remove the unfinished workspace");
            }
            Err(error)
        }
    }
}

fn initialize_workspace_repository(path: &Path) -> Result<()> {
    let mut command = crate::git::command(crate::git::Environment::Inherited);
    command
        .args(["init", "--quiet", "--initial-branch", "main"])
        .current_dir(path);
    let output = command.output()?;
    if !output.status.success() {
        return Err(Error::Internal(
            "failed to initialize workspace Git repository".into(),
        ));
    }
    Ok(())
}

fn validate_workspace_boundaries(
    path: &Path,
    state_dir: &Path,
    tls: Option<&TlsConfig>,
) -> Result<()> {
    let state_dir = fs::canonicalize(state_dir)?;
    if path.starts_with(&state_dir) || state_dir.starts_with(path) {
        return Err(Error::Invalid(
            "gateway state directory and chat workspace must not overlap".into(),
        ));
    }
    let extensions = crate::harness::mobius::extensions::extensions_path(&state_dir);
    if path.starts_with(&extensions)
        || extensions.starts_with(path)
        || fs::canonicalize(&extensions)
            .is_ok_and(|extensions| path.starts_with(&extensions) || extensions.starts_with(path))
    {
        return Err(Error::Invalid(
            "extension store and chat workspace must not overlap".into(),
        ));
    }
    if tls.is_some_and(|tls| {
        tls.private_keys()
            .any(|key| fs::canonicalize(key).is_ok_and(|key| key.starts_with(path)))
    }) {
        return Err(Error::Invalid(
            "TLS private key must be stored outside every chat workspace".into(),
        ));
    }
    Ok(())
}

pub(crate) fn workspace_id(path: &Path) -> String {
    let digest = sha2::Sha256::digest(path.as_os_str().as_encoded_bytes());
    format!("path-v1:{digest:x}")
}

pub(crate) fn local_user_name() -> Option<String> {
    ["USER", "USERNAME"]
        .into_iter()
        .find_map(|name| env::var(name).ok().filter(|value| !value.trim().is_empty()))
}
