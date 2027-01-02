//! The image of a hard disk or CD-ROM, whatever the bus of its drive

use anyhow::{Context, Result, bail};
#[cfg(feature = "mmap")]
use memmap2::MmapMut;
#[cfg(feature = "mmap")]
use std::fs::File;
use std::path::{Path, PathBuf};

pub trait DiskImage: Send {
    fn byte_len(&self) -> usize;
    fn read_bytes(&self, offset: usize, length: usize) -> Vec<u8>;
    fn write_bytes(&mut self, offset: usize, data: &[u8]);
    fn media_bytes(&self) -> Option<&[u8]>;
    fn image_path(&self) -> Option<&Path>;
    fn branch_media(&mut self, _path: &Path) -> Result<()> {
        bail!("branch_media not supported");
    }
}

pub(crate) struct FileDiskImage {
    /// Disk contents
    #[cfg(feature = "mmap")]
    disk: MmapMut,

    #[cfg(not(feature = "mmap"))]
    disk: Vec<u8>,

    /// The image file, which holds the lock. Some systems drop the lock when the file is
    /// closed, even if it's still mapped. Fields are dropped in order: this one must come after
    /// `disk`, for the file to be closed only once it's no longer mapped.
    #[cfg(feature = "mmap")]
    _file: File,

    /// Path where the original image resides
    path: PathBuf,
}

impl FileDiskImage {
    pub(crate) fn open(filename: &Path, writable: bool) -> Result<Self> {
        Self::open_file(filename, writable)
    }

    pub(crate) fn open_block_sized(
        filename: &Path,
        writable: bool,
        block_size: usize,
    ) -> Result<Self> {
        let image = Self::open_file(filename, writable)?;
        if !image.byte_len().is_multiple_of(block_size) {
            bail!(
                "Cannot load disk image {}: not multiple of {}",
                filename.display(),
                block_size
            );
        }
        Ok(image)
    }

    fn open_file(filename: &Path, writable: bool) -> Result<Self> {
        if !filename.exists() {
            bail!("File not found: {}", filename.display());
        }

        #[cfg(feature = "mmap")]
        let (disk, file) = Self::mmap_file(filename, writable)?;

        #[cfg(not(feature = "mmap"))]
        let disk = {
            let _ = writable;

            use std::fs;

            fs::read(filename)
                .with_context(|| format!("Failed to open file {}", filename.display()))?
        };

        Ok(Self {
            disk,
            #[cfg(feature = "mmap")]
            _file: file,
            path: filename.to_path_buf(),
        })
    }

    /// Opens, locks and maps an image file. The lock lasts until the file is closed.
    #[cfg(feature = "mmap")]
    fn mmap_file(filename: &Path, writable: bool) -> Result<(MmapMut, File)> {
        use fs2::FileExt;
        use std::fs::OpenOptions;

        if !filename.exists() {
            bail!("File not found: {}", filename.display());
        }
        let mut f = OpenOptions::new()
            .read(true)
            .write(writable)
            .open(filename)
            .with_context(|| format!("Failed to open {}", filename.display()))?;
        f.try_lock_exclusive()
            .with_context(|| format!("Failed to lock {}", filename.display()))?;
        let disk = Self::mmap_locked(&mut f, filename, writable)?;
        Ok((disk, f))
    }

    /// Maps an open image file, which the caller has locked
    #[cfg(feature = "mmap")]
    fn mmap_locked(f: &mut File, filename: &Path, writable: bool) -> Result<MmapMut> {
        use std::io::{Seek, SeekFrom};

        let file_size = f.seek(SeekFrom::End(0))? as usize;
        f.seek(SeekFrom::Start(0))?;
        let mmapped = unsafe {
            use memmap2::MmapOptions;

            let mut mmap = MmapOptions::new();
            let mmap = mmap.len(file_size);

            if writable {
                mmap.map_mut(&*f)
            } else {
                // Using map_copy lets us keep the file read-only while still returning an MmapMut.
                mmap.map_copy(&*f)
            }
            .with_context(|| format!("Failed to mmap file {}", filename.display()))?
        };
        Ok(mmapped)
    }
}

impl DiskImage for FileDiskImage {
    fn byte_len(&self) -> usize {
        self.disk.len()
    }

    fn read_bytes(&self, offset: usize, length: usize) -> Vec<u8> {
        self.disk[offset..(offset + length)].to_vec()
    }

    fn write_bytes(&mut self, offset: usize, data: &[u8]) {
        self.disk[offset..(offset + data.len())].copy_from_slice(data);
    }

    fn media_bytes(&self) -> Option<&[u8]> {
        Some(&self.disk)
    }

    fn image_path(&self) -> Option<&Path> {
        Some(self.path.as_ref())
    }

    fn branch_media(&mut self, path: &Path) -> Result<()> {
        #[cfg(feature = "mmap")]
        {
            use fs2::FileExt;
            use std::fs::OpenOptions;
            use std::io::Write;

            // Writing the file would empty the image, which is still mapped
            if let (Ok(new), Ok(old)) = (path.canonicalize(), self.path.canonicalize())
                && new == old
            {
                bail!("The disk already uses {}", path.display());
            }

            // Create a fresh disk file. One that exists is emptied only once it's locked: it may
            // be the image of another disk.
            let mut f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)?;
            f.try_lock_exclusive()
                .with_context(|| format!("Failed to lock {}", path.display()))?;
            f.set_len(0)?;
            f.write_all(&self.disk)?;
            // The old file is closed once it's no longer mapped
            self.disk = Self::mmap_locked(&mut f, path, true)?;
            self._file = f;
            self.path = path.to_path_buf();
            Ok(())
        }
        #[cfg(not(feature = "mmap"))]
        {
            let _ = path;
            bail!("Requires 'mmap' feature");
        }
    }
}

#[cfg(all(test, feature = "mmap"))]
mod tests {
    use super::*;

    #[test]
    fn branching_off_to_its_own_file_is_refused() {
        let dir = std::env::temp_dir().join(format!("snow-branch-self-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.img");
        let data = vec![0x11; 1024 * 1024];
        std::fs::write(&path, &data).unwrap();

        let mut image = FileDiskImage::open(&path, true).unwrap();
        let refused = image.branch_media(&dir.join(".").join("a.img")).is_err();
        drop(image);
        assert!(std::fs::read(&path).unwrap() == data);
        assert!(refused);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
