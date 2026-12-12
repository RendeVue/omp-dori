//! Inspects worker workspace directories and opens regular files beneath them.

use std::fs::File;
use std::io;
use std::path::{Component, Path};

use rustix::fs::{self, Mode, OFlags};

use super::{Directory, FILE_FLAGS, open_dir};

pub(super) fn require_empty(dir: &File) -> io::Result<()> {
    for entry in fs::Dir::read_from(dir)? {
        if !matches!(entry?.file_name().to_bytes(), b"." | b"..") {
            return Err(io::Error::other("workspace staging directory is not empty"));
        }
    }
    Ok(())
}

impl Directory {
    pub(in crate::worker) fn open_file(&self, path: &Path) -> io::Result<(File, u64)> {
        let spelling = path.as_os_str().as_encoded_bytes();
        if spelling.ends_with(b"/") || spelling.ends_with(b"/.") {
            return Err(io::Error::other("workspace read requires a regular file"));
        }
        let path = if path.is_absolute() {
            path.strip_prefix(&self.cwd).map_err(|_| outside())?
        } else {
            path
        };
        let mut parts = path.components();
        let Some(Component::Normal(name)) = parts.next_back() else {
            return Err(outside());
        };
        let mut directory = None;
        for part in parts {
            match part {
                Component::Normal(name) => {
                    directory = Some(open_dir(directory.as_ref().unwrap_or(&self.work), name)?);
                }
                Component::CurDir => {}
                _ => return Err(outside()),
            }
        }
        let parent = directory.as_ref().unwrap_or(&self.work);
        let file = File::from(fs::openat(
            parent,
            name,
            FILE_FLAGS | OFlags::RDONLY | OFlags::NOCTTY,
            Mode::empty(),
        )?);
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other("workspace read requires a regular file"));
        }
        Ok((file, metadata.len()))
    }
}

fn outside() -> io::Error {
    io::Error::other("file path must stay inside the worker workspace")
}
