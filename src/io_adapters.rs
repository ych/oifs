//! Standard [`std::io::{Read, Write, Seek}`] cursor adapters over OIFS file handles.
//!
//! These lightweight, zero-allocation wrappers let OIFS files integrate directly
//! with `BufReader`, `std::io::copy`, `serde_json::from_reader`, and other
//! standard-library consumers without copying whole files up front.

use std::io::{self, Read, Seek, SeekFrom, Write};

use crate::disk::{DiskManagerError, FileReadHandle};
use crate::shared_volume::{SharedFileReader, SharedFileWriter};

#[inline]
fn disk_err_to_io(err: DiskManagerError) -> io::Error {
    match err {
        DiskManagerError::Io(io_err) => io_err,
        DiskManagerError::ReadOnly => {
            io::Error::new(io::ErrorKind::PermissionDenied, "OIFS image is read-only")
        }
        other => io::Error::other(other),
    }
}

#[inline]
fn compute_seek_pos(current: u64, size: u64, from: SeekFrom) -> io::Result<u64> {
    let target = match from {
        SeekFrom::Start(pos) => Some(pos),
        SeekFrom::End(delta) => size.checked_add_signed(delta),
        SeekFrom::Current(delta) => current.checked_add_signed(delta),
    };
    target.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Seek to negative or overflowing file position",
        )
    })
}

/// Stateful [`Read`] + [`Seek`] adapter over a pinned [`FileReadHandle`].
pub struct FileReadCursor<'h, 's, 'a> {
    handle: &'h FileReadHandle<'s, 'a>,
    pos: u64,
}

impl<'h, 's, 'a> FileReadCursor<'h, 's, 'a> {
    /// Creates a new cursor positioned at byte offset `0`.
    #[inline]
    pub fn new(handle: &'h FileReadHandle<'s, 'a>) -> Self {
        Self { handle, pos: 0 }
    }

    /// Returns the current cursor byte offset.
    #[inline]
    pub fn position(&self) -> u64 {
        self.pos
    }

    /// Returns the logical file size in bytes.
    #[inline]
    pub fn size(&self) -> u64 {
        self.handle.size()
    }
}

impl Read for FileReadCursor<'_, '_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.handle.read_at(self.pos, buf).map_err(disk_err_to_io)?;
        self.pos = self.pos.saturating_add(n as u64);
        Ok(n)
    }
}

impl Seek for FileReadCursor<'_, '_, '_> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let next = compute_seek_pos(self.pos, self.handle.size(), from)?;
        self.pos = next;
        Ok(next)
    }
}

/// Stateful [`Read`] + [`Seek`] adapter over a [`SharedFileReader`].
pub struct SharedFileCursor<'r> {
    reader: &'r SharedFileReader,
    pos: u64,
}

impl<'r> SharedFileCursor<'r> {
    /// Creates a new cursor positioned at byte offset `0`.
    #[inline]
    pub fn new(reader: &'r SharedFileReader) -> Self {
        Self { reader, pos: 0 }
    }

    /// Returns the current cursor byte offset.
    #[inline]
    pub fn position(&self) -> u64 {
        self.pos
    }

    /// Returns the logical file size in bytes.
    #[inline]
    pub fn size(&self) -> u64 {
        self.reader.size()
    }
}

impl Read for SharedFileCursor<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.reader.read_at(self.pos, buf).map_err(disk_err_to_io)?;
        self.pos = self.pos.saturating_add(n as u64);
        Ok(n)
    }
}

impl Seek for SharedFileCursor<'_> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let next = compute_seek_pos(self.pos, self.reader.size(), from)?;
        self.pos = next;
        Ok(next)
    }
}

/// Stateful [`Read`] + [`Write`] + [`Seek`] adapter over a [`SharedFileWriter`].
///
/// Writes update the writer's in-memory staged buffer; [`Write::flush`] is a
/// no-op because durability and atomic publication happen on
/// [`SharedFileWriter::commit`].
pub struct SharedWriteCursor<'w> {
    writer: &'w mut SharedFileWriter,
    pos: u64,
}

impl<'w> SharedWriteCursor<'w> {
    /// Creates a new cursor positioned at byte offset `0`.
    #[inline]
    pub fn new(writer: &'w mut SharedFileWriter) -> Self {
        Self { writer, pos: 0 }
    }

    /// Returns the current cursor byte offset.
    #[inline]
    pub fn position(&self) -> u64 {
        self.pos
    }

    /// Returns the current logical file size (staged length if modified).
    #[inline]
    pub fn size(&self) -> u64 {
        self.writer.size()
    }
}

impl Read for SharedWriteCursor<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.writer.read_at(self.pos, buf).map_err(disk_err_to_io)?;
        self.pos = self.pos.saturating_add(n as u64);
        Ok(n)
    }
}

impl Write for SharedWriteCursor<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writer
            .write_at(self.pos, buf)
            .map_err(disk_err_to_io)?;
        self.pos = self.pos.saturating_add(buf.len() as u64);
        Ok(buf.len())
    }

    /// No-op: staged writes are atomically committed via [`SharedFileWriter::commit`].
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for SharedWriteCursor<'_> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let next = compute_seek_pos(self.pos, self.writer.size(), from)?;
        self.pos = next;
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::CompressionMode;
    use crate::open_options::OpenOptions;
    use crate::shared_lock::SharedDiskOptions;
    use crate::shared_volume::SharedVolume;
    use std::io::{BufRead, BufReader};
    use tempfile::tempdir;

    #[test]
    fn test_file_read_cursor_read_seek_and_bufreader() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cursor.img");
        let dm = OpenOptions::new().size_mb(8).open(&path).unwrap();
        let payload = b"alpha\nbeta\ngamma\n";
        let id = dm
            .create_file_with_data(0, "lines.txt", payload, CompressionMode::Never)
            .unwrap();

        let session = dm.begin_read();
        let handle = session.open_file(id).unwrap();
        let mut cursor = handle.cursor();
        assert_eq!(cursor.position(), 0);
        assert_eq!(cursor.size(), payload.len() as u64);

        let mut sink = Vec::new();
        io::copy(&mut cursor, &mut sink).unwrap();
        assert_eq!(sink, payload);
        assert_eq!(cursor.position(), payload.len() as u64);

        assert_eq!(cursor.seek(SeekFrom::Start(6)).unwrap(), 6);
        let mut part = [0u8; 4];
        cursor.read_exact(&mut part).unwrap();
        assert_eq!(&part, b"beta");
        assert_eq!(cursor.seek(SeekFrom::Current(-4)).unwrap(), 6);
        assert_eq!(cursor.seek(SeekFrom::End(-6)).unwrap(), 11);
        assert_eq!(
            cursor.seek(SeekFrom::Start(0)).unwrap(),
            0
        );
        assert_eq!(
            cursor.seek(SeekFrom::Current(-1)).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let lines: Vec<String> = BufReader::new(handle.cursor())
            .lines()
            .map(Result::unwrap)
            .collect();
        assert_eq!(lines, vec!["alpha", "beta", "gamma"]);
    }

    #[test]
    fn test_shared_read_and_write_cursors() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("shared_cursor.img");
        let vol = SharedVolume::create(&path, 8 * 1024 * 1024, SharedDiskOptions::default())
            .unwrap();

        {
            let mut writer = vol.create_write("/doc.txt").unwrap();
            let mut wcur = writer.cursor();
            wcur.write_all(b"hello world!").unwrap();
            wcur.flush().unwrap();
            assert_eq!(wcur.seek(SeekFrom::Start(6)).unwrap(), 6);
            wcur.write_all(b"OIFS").unwrap();
            assert_eq!(wcur.seek(SeekFrom::Start(0)).unwrap(), 0);
            let mut check = String::new();
            wcur.read_to_string(&mut check).unwrap();
            assert_eq!(check, "hello OIFSd!");
            assert_eq!(
                wcur.seek(SeekFrom::End(-100)).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
            writer.commit().unwrap();
        }

        let reader = vol.open_read("/doc.txt").unwrap();
        let mut rcur = reader.cursor();
        let mut out = Vec::new();
        io::copy(&mut rcur, &mut out).unwrap();
        assert_eq!(out, b"hello OIFSd!");
        assert_eq!(rcur.seek(SeekFrom::End(-6)).unwrap(), 6);
        let mut tail = [0u8; 6];
        rcur.read_exact(&mut tail).unwrap();
        assert_eq!(&tail, b"OIFSd!");
    }
}
