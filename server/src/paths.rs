#[cfg(unix)]
use std::path::Component;
use std::path::{Path, PathBuf};

// File identities must round-trip. On Unix a backslash is part of the name.
pub(crate) fn project_path_text(root: &Path, relative: &Path) -> Result<String, String> {
    let Some(name) = relative.to_str() else {
        let mut directory = root.to_owned();
        directory.extend(relative.iter().take_while(|part| part.to_str().is_some()));
        let parent = directory
            .to_str()
            .ok_or("The containing directory is not valid UTF-8")?;
        let label = protocol::visible_file_path(&parent.replace(std::path::MAIN_SEPARATOR, "/"));
        return Err(format!(
            "Rename or remove the non-UTF-8 entry in '{label}'."
        ));
    };
    Ok(name.replace(std::path::MAIN_SEPARATOR, "/"))
}

pub(crate) const SSH_WORKSPACE_ROOTS_REMOVED: &str = "SSH workspace roots are no longer supported. Connect to the Tyde server that owns the project and use its filesystem paths.";

pub(crate) fn reject_ssh_workspace_roots(
    roots: impl IntoIterator<Item = impl AsRef<str>>,
) -> Result<(), String> {
    if roots.into_iter().any(|root| {
        root.as_ref()
            .trim_start()
            .get(.."ssh://".len())
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("ssh://"))
    }) {
        return Err(SSH_WORKSPACE_ROOTS_REMOVED.to_owned());
    }
    Ok(())
}

pub fn home_dir() -> Result<PathBuf, String> {
    home_dir_from_env(|name| std::env::var(name).ok())
}

pub(crate) fn execution_home_dir() -> Result<PathBuf, String> {
    home_dir_from_env(|name| tyde_process_env::launch::environment_var(name).ok())
}

fn home_dir_from_env<F>(mut env: F) -> Result<PathBuf, String>
where
    F: FnMut(&str) -> Option<String>,
{
    if let Some(home) = non_empty_env_path(&mut env, "HOME") {
        return Ok(home);
    }

    if let Some(home) = non_empty_env_path(&mut env, "USERPROFILE") {
        return Ok(home);
    }

    match (
        non_empty_env_value(&mut env, "HOMEDRIVE"),
        non_empty_env_value(&mut env, "HOMEPATH"),
    ) {
        (Some(drive), Some(path)) => Ok(PathBuf::from(format!("{drive}{path}"))),
        _ => Err("Cannot determine home directory".to_string()),
    }
}

fn non_empty_env_path<F>(env: &mut F, name: &str) -> Option<PathBuf>
where
    F: FnMut(&str) -> Option<String>,
{
    non_empty_env_value(env, name).map(PathBuf::from)
}

fn non_empty_env_value<F>(env: &mut F, name: &str) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    env(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[cfg(unix)]
pub(crate) fn open_regular_file_beneath(
    canonical_root: &Path,
    relative_path: &Path,
) -> Result<std::fs::File, String> {
    use rustix::fs::{Mode, OFlags, open, openat};

    let directory_flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::DIRECTORY;
    let mut directory = open(Path::new("/"), directory_flags, Mode::empty())
        .map_err(|error| format!("Failed to open canonical filesystem root: {error}"))?;
    for component in canonical_root.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(part) => {
                directory =
                    openat(&directory, part, directory_flags, Mode::empty()).map_err(|error| {
                        format!(
                            "Failed to open canonical project directory '{}': {error}",
                            canonical_root.display()
                        )
                    })?;
            }
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                return Err(format!(
                    "invalid canonical project root '{}'",
                    canonical_root.display()
                ));
            }
        }
    }

    let components = relative_path.components().collect::<Vec<_>>();
    let Some((last, parents)) = components.split_last() else {
        return Err("Path must name a file within the project root".to_owned());
    };
    for component in parents {
        let Component::Normal(part) = component else {
            return Err("regular-file path was not normalized".to_owned());
        };
        directory = openat(&directory, *part, directory_flags, Mode::empty()).map_err(|error| {
            format!(
                "Failed to open workspace file parent '{}': {error}",
                relative_path.display()
            )
        })?;
    }
    let Component::Normal(file_name) = last else {
        return Err("regular-file path was not normalized".to_owned());
    };
    let file = openat(
        &directory,
        *file_name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|error| {
        format!(
            "Failed to securely open workspace file '{}': {error}",
            relative_path.display()
        )
    })?;
    let file = std::fs::File::from(file);
    let metadata = file.metadata().map_err(|error| {
        format!(
            "Failed to inspect workspace file '{}': {error}",
            relative_path.display()
        )
    })?;
    if !metadata.file_type().is_file() {
        return Err(format!(
            "workspace target '{}' is not a regular file",
            relative_path.display()
        ));
    }
    Ok(file)
}

#[cfg(windows)]
pub(crate) fn open_regular_file_beneath(
    canonical_root: &std::path::Path,
    relative_path: &std::path::Path,
) -> Result<std::fs::File, String> {
    use std::ffi::OsString;
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;

    let file = std::fs::File::open(canonical_root.join(relative_path))
        .map_err(|error| error.to_string())?;
    let mut buffer = vec![0_u16; 32_768];
    // Verify the path of the handle we will read, not another lookup of its name.
    let length = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            0,
        )
    } as usize;
    if length == 0 || length >= buffer.len() {
        return Err("Could not resolve the opened file".to_owned());
    }
    let opened = PathBuf::from(OsString::from_wide(&buffer[..length]));
    if opened != canonical_root.join(relative_path)
        || !file
            .metadata()
            .map_err(|error| error.to_string())?
            .is_file()
    {
        return Err(
            "The opened file is not a regular file at the requested workspace path".to_owned(),
        );
    }
    Ok(file)
}
