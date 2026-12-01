use crate::harness::Secrets;
use crate::storage::{Error, Result};
use qo_protocol::ErrorReason;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

fn invalid(message: &'static str) -> Error {
    Error::Workspace {
        reason: ErrorReason::InvalidParams,
        message,
    }
}

// Preserve the declared path for the next lookup, including links in its ancestors.
pub(crate) fn ordinary(path: &Path) -> Result<String> {
    let path = path
        .to_str()
        .ok_or_else(|| invalid("path is not valid Unicode"))?;
    #[cfg(windows)]
    {
        if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
            return Ok(format!(r"\\{unc}"));
        }
        if let Some(drive) = path.strip_prefix(r"\\?\") {
            if drive.as_bytes().get(1) != Some(&b':') {
                return Err(invalid("path has no ordinary Windows filesystem spelling"));
            }
            return Ok(drive.to_owned());
        }
    }
    Ok(path.to_owned())
}

fn real(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(io::Error::other("path must be absolute"));
    }
    let resolved = fs::canonicalize(path)?;
    #[cfg(windows)]
    if path.as_os_str().as_encoded_bytes().starts_with(br"\\?\") {
        let declared = ordinary(path).map_err(io::Error::other)?;
        if fs::canonicalize(declared).ok().as_ref() != Some(&resolved) {
            return Err(io::Error::other(
                "declared path has no equivalent ordinary spelling",
            ));
        }
    }
    let public = ordinary(&resolved).map_err(io::Error::other)?;
    #[cfg(windows)]
    if fs::canonicalize(&public).ok().as_ref() != Some(&resolved) {
        return Err(io::Error::other(
            "resolved path has no equivalent ordinary spelling",
        ));
    }
    Ok(PathBuf::from(public))
}

fn public_path(declared: &Path, resolved: &Path, secrets: &Secrets) -> Result<String> {
    let declared = ordinary(declared)?;
    let resolved = ordinary(resolved)?;
    // Redacting part of a path in a Task or a factory argument would select another location.
    if secrets.text(&declared) != declared || secrets.text(&resolved) != resolved {
        return Err(invalid("workspace path contains a credential"));
    }
    Ok(resolved)
}

// Missing directories still reserve their location through the links that remain on disk.
fn missing_destination(path: &Path) -> io::Result<PathBuf> {
    for ancestor in path.ancestors().skip(1) {
        match real(ancestor) {
            Ok(parent) => {
                let tail = path.strip_prefix(ancestor).expect("ancestor of this path");
                return Ok(parent.join(tail));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("cannot resolve any ancestor"))
}

#[cfg(windows)]
fn within(child: &Path, parent: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
    let mut child = child.components();
    parent.components().all(|p| {
        let Some(c) = child.next() else { return false };
        let a: Vec<_> = c.as_os_str().encode_wide().collect();
        let b: Vec<_> = p.as_os_str().encode_wide().collect();
        // SAFETY: both buffers remain valid for the specified numbers of UTF-16 units.
        unsafe {
            CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, 1)
                == CSTR_EQUAL
        }
    })
}

#[cfg(not(windows))]
fn within(child: &Path, parent: &Path) -> bool {
    child.starts_with(parent)
}

fn overlaps(a: &Path, b: &Path) -> bool {
    within(a, b) || within(b, a)
}

pub(crate) struct Workspaces {
    pub root: PathBuf,
    private: [PathBuf; 3],
}

impl Workspaces {
    pub fn new(
        default_root: PathBuf,
        setting: Option<&Path>,
        private: [PathBuf; 3],
    ) -> io::Result<Self> {
        let root = setting.unwrap_or(&default_root);
        if !root.is_absolute() {
            return Err(io::Error::other("workspacesRoot must be absolute"));
        }
        fs::create_dir_all(root)?;
        let root = real(root)?;
        for (name, path) in ["runtime", "config", "state"].into_iter().zip(&private) {
            if !path.try_exists()? {
                crate::discovery::private_dir(path)?;
            }
            if overlaps(&root, &real(path)?) {
                return Err(io::Error::other(format!(
                    "workspacesRoot overlaps the QO {name} directory"
                )));
            }
        }
        Ok(Self { root, private })
    }

    pub fn is_default_cwd(&self, id: &str, cwd: &Path) -> bool {
        let expected = self.root.join(id);
        within(cwd, &expected) && within(&expected, cwd)
    }

    pub fn check<'a>(
        &self,
        cwd: &Path,
        managed: bool,
        forbidden: &[String],
        other_tasks: &[String],
        mut running: impl Iterator<Item = &'a PathBuf>,
        secrets: &Secrets,
    ) -> Result<(String, Vec<String>)> {
        let forbidden = forbidden
            .iter()
            .map(|root| {
                let root = Path::new(root);
                let resolved = real(root).map_err(|_| {
                    invalid("forbiddenRoot must be an existing, resolvable absolute path")
                })?;
                public_path(root, &resolved, secrets)
            })
            .collect::<Result<Vec<_>>>()?;
        if !cwd.is_absolute() {
            return Err(invalid("cwd must be absolute"));
        }
        // The managed root itself may have been removed since startup.
        let (candidate, missing) = match real(cwd) {
            Ok(path) if path.is_dir() => (path, false),
            Ok(_) => return Err(invalid("cwd is not a directory")),
            Err(e) if managed && e.kind() == io::ErrorKind::NotFound => (
                missing_destination(cwd)
                    .map_err(|_| invalid("cannot resolve managed cwd parent"))?,
                true,
            ),
            Err(_) => return Err(invalid("cwd does not exist or cannot be resolved")),
        };
        let resolved_cwd = public_path(cwd, &candidate, secrets)?;
        if forbidden
            .iter()
            .any(|root| overlaps(&candidate, Path::new(root)))
        {
            return Err(invalid("cwd overlaps a forbiddenRoot"));
        }
        for path in &self.private {
            let private = real(path).map_err(|_| invalid("cannot resolve QO private directory"))?;
            if within(&candidate, &private) {
                return Err(invalid("cwd is inside a QO private directory"));
            }
        }
        if running.any(|p| overlaps(&candidate, p))
            || other_tasks.iter().any(|p| {
                let path = Path::new(p);
                let occupied = real(path)
                    .or_else(|e| match e.kind() {
                        io::ErrorKind::NotFound => missing_destination(path),
                        _ => Err(e),
                    })
                    .unwrap_or_else(|_| path.to_owned());
                overlaps(&candidate, &occupied)
            })
        {
            return Err(Error::Workspace {
                reason: ErrorReason::Conflict,
                message: "cwd overlaps another open task's working directory",
            });
        }
        if missing {
            fs::create_dir_all(&candidate).map_err(|_| invalid("cannot create managed cwd"))?;
            if real(&candidate).ok().as_deref() != Some(&candidate) {
                return Err(invalid("managed cwd changed during creation"));
            }
        }
        Ok((resolved_cwd, forbidden))
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn ordinary_drive_and_unc_paths_and_case_insensitive_components() {
        for (input, expected) in [
            (r"\\?\C:\work", r"C:\work"),
            (r"\\?\UNC\server\share\work", r"\\server\share\work"),
            (r"\\server\share\work", r"\\server\share\work"),
        ] {
            assert_eq!(ordinary(Path::new(input)).unwrap(), expected);
        }
        assert!(within(Path::new(r"C:\École\A"), Path::new(r"c:\éCOLE\a")));
        assert!(within(
            Path::new(r"\\SERVER\Share\Dir"),
            Path::new(r"\\server\share")
        ));
        assert!(!overlaps(Path::new(r"C:\Work"), Path::new(r"C:\Workshop")));
    }
}
